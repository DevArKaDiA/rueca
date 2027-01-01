//! The vectors pass of `rueca index --embed` (RFC 0007 §5.6) with the
//! deterministic hashing embedder: lexical first, then vectors; a
//! re-index of an unchanged tree embeds nothing and publishes once; the
//! store cache is shared across repositories.

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rueca_embed::hashing::HashingEmbedder;
use rueca_embed::{Embedder, ModelMeta};
use rueca_index::refs::{RefIndexOptions, index_ref_with_embedder};
use rueca_index::vectors::TEXT_BUILDER_VERSION;
use rueca_index::{EmbedConfig, EmbedderLoader, IndexOptions, IndexReport, Interrupted, index_worktree_with_embedder};
use rueca_segment::Store;
use rueca_segment::progress::EmbedProgress;

/// A loader of the hashing embedder that counts model loads and can
/// pretend its weights are missing.
struct Hashing {
    dims: usize,
    loads: AtomicUsize,
    weights: bool,
}

impl Hashing {
    fn new(dims: usize) -> Hashing {
        Hashing { dims, loads: AtomicUsize::new(0), weights: true }
    }

    fn embedder(&self, cfg: &EmbedConfig) -> HashingEmbedder {
        HashingEmbedder::new(self.dims, TEXT_BUILDER_VERSION, cfg.max_tokens)
    }
}

impl EmbedderLoader for Hashing {
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta> {
        Ok(self.embedder(cfg).meta().clone())
    }

    fn check(&self, _: &EmbedConfig) -> anyhow::Result<()> {
        anyhow::ensure!(self.weights, "weights missing; run `rueca models pull hashing`");
        Ok(())
    }

    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(self.embedder(cfg)))
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn repo(root: &Path) {
    write(
        root,
        "app/config.py",
        "def load_settings(path):\n    \"\"\"Read the settings file.\"\"\"\n    return parse(open(path).read())\n\n\nclass Store:\n    def get(self, key):\n        return self.data[key]\n",
    );
    write(root, "app/draw.py", "def draw_widget(canvas):\n    canvas.paint()\n\nLIMIT = 3\n");
    write(root, "README.md", "# App\n\n## Settings\n\nWhere settings come from.\n");
}

fn opts(root: &Path, store: &Path, cfg: Option<EmbedConfig>) -> IndexOptions {
    IndexOptions { root: root.to_path_buf(), store: store.to_path_buf(), embed: cfg, ..IndexOptions::default() }
}

fn embed(dims: Option<usize>) -> Option<EmbedConfig> {
    Some(EmbedConfig { preset: "hashing".into(), dims, ..EmbedConfig::default() })
}

fn vectors_of(store: &Path, report: &IndexReport) -> (usize, usize) {
    let seg = Store::open(store).unwrap().open_segment(&report.segment.id).unwrap();
    let v = seg.vectors().unwrap().expect("segment has vectors");
    (v.len(), v.dims())
}

#[test]
fn cold_then_warm_index() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("app-repo"), base.join("store"));
    repo(&root);
    let loader = Hashing::new(64);

    // Cold: lexical first, then the copy with vectors replaces it.
    let cold = index_worktree_with_embedder(&opts(&root, &store, embed(Some(32))), &[], &loader).unwrap();
    let v = cold.vectors.clone().expect("vectors report");
    // load_settings, Store, Store.get, draw_widget, two sections; not LIMIT, not files.
    assert_eq!((v.units, v.cached, v.embedded, v.publications, v.dims), (6, 0, 6, 2, 32));
    assert!(v.tokens > 0);
    assert_eq!(vectors_of(&store, &cold), (6, 32));
    assert_eq!(loader.loads.load(Ordering::SeqCst), 1);
    let s = Store::open(&store).unwrap();
    let entries = s.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].segment_id, cold.segment.id);
    // The lexical segment of the first publication was replaced and removed.
    let segs = fs::read_dir(store.join("segments")).unwrap().count();
    assert_eq!(segs, 1);

    // Warm: every vector cached, one publication, no model load.
    let warm = index_worktree_with_embedder(&opts(&root, &store, embed(Some(32))), &[], &loader).unwrap();
    let w = warm.vectors.clone().unwrap();
    assert_eq!((w.units, w.cached, w.embedded, w.publications), (6, 6, 0, 1));
    assert_eq!(loader.loads.load(Ordering::SeqCst), 1);
    assert_eq!(vectors_of(&store, &warm), (6, 32));

    // A one-file change embeds only that file's changed symbols.
    write(&root, "app/draw.py", "def draw_widget(canvas):\n    canvas.paint(fast=True)\n\nLIMIT = 3\n");
    let edit = index_worktree_with_embedder(&opts(&root, &store, embed(Some(32))), &[], &loader).unwrap();
    assert_eq!(edit.vectors.unwrap().embedded, 1);

    // Another width re-quantizes from the cache: nothing is embedded.
    let wide = index_worktree_with_embedder(&opts(&root, &store, embed(None)), &[], &loader).unwrap();
    assert_eq!(wide.vectors.clone().unwrap().embedded, 0);
    assert_eq!(vectors_of(&store, &wide), (6, 64));
}

#[test]
fn cache_is_shared_across_repositories() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let store = base.join("store");
    let (a, b) = (base.join("one"), base.join("two"));
    repo(&a);
    repo(&b);
    let loader = Hashing::new(64);
    let first = index_worktree_with_embedder(&opts(&a, &store, embed(None)), &[], &loader).unwrap();
    assert_eq!(first.vectors.unwrap().embedded, 6);
    // Same texts (paths and qualified names are repository-relative).
    let second = index_worktree_with_embedder(&opts(&b, &store, embed(None)), &[], &loader).unwrap();
    let r = second.vectors.unwrap();
    assert_eq!((r.embedded, r.cached, r.publications), (0, 6, 1));
}

#[test]
fn missing_weights_fail_when_required_and_warn_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("r"), base.join("store"));
    repo(&root);
    let loader = Hashing { weights: false, ..Hashing::new(16) };
    let err = index_worktree_with_embedder(&opts(&root, &store, embed(None)), &[], &loader).unwrap_err();
    assert!(format!("{err:#}").contains("rueca models pull"), "{err:#}");
    // Nothing was published.
    assert!(Store::open(&store).unwrap().entries().unwrap().is_empty());
    // Configured, not required: lexical with a warning.
    let cfg = EmbedConfig { required: false, ..embed(None).unwrap() };
    let lexical = index_worktree_with_embedder(&opts(&root, &store, Some(cfg)), &[], &loader).unwrap();
    assert!(lexical.vectors.is_none());
    let seg = Store::open(&store).unwrap().open_segment(&lexical.segment.id).unwrap();
    assert!(seg.vectors().unwrap().is_none());
    // Without `embed`, nothing about vectors.
    let plain = index_worktree_with_embedder(&opts(&root, &store, None), &[], &loader).unwrap();
    assert!(plain.vectors.is_none());
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
    // A width beyond the model's is refused.
    let wide = index_worktree_with_embedder(&opts(&root, &store, embed(Some(999))), &[], &Hashing::new(16));
    assert!(wide.is_err());
}

/// Runs git in `dir`; `false` when git is unavailable.
fn git(dir: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn ref_opts(root: &Path, store: &Path, name: &str, cfg: Option<EmbedConfig>) -> RefIndexOptions {
    RefIndexOptions {
        root: root.to_path_buf(),
        name: name.into(),
        store: store.to_path_buf(),
        threads: Some(2),
        embed: cfg,
        ..RefIndexOptions::default()
    }
}

/// Ref snapshots share the store vector cache: a ref whose symbols another
/// ref already embedded embeds nothing, a ref with one changed function
/// embeds that function only; a lexical ref snapshot is indexed again when
/// vectors are asked for.
#[test]
fn cache_is_shared_across_refs() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("repo"), base.join("store"));
    repo(&root);
    if !git(&root, &["init", "-q", "-b", "main"]) {
        eprintln!("skipped: git unavailable");
        return;
    }
    assert!(git(&root, &["add", "-A"]) && git(&root, &["commit", "-q", "-m", "one"]));
    assert!(git(&root, &["branch", "copy"]) && git(&root, &["checkout", "-q", "-b", "feature"]));
    write(&root, "app/draw.py", "def draw_widget(canvas):\n    canvas.paint(fast=True)\n\nLIMIT = 3\n");
    assert!(git(&root, &["commit", "-q", "-am", "two"]) && git(&root, &["checkout", "-q", "copy"]));
    assert!(git(&root, &["commit", "-q", "--allow-empty", "-m", "three"]));
    let loader = Hashing::new(32);

    // A lexical ref snapshot first: asking for vectors indexes it again.
    let plain = index_ref_with_embedder(&ref_opts(&root, &store, "main", None), &loader).unwrap();
    assert!(plain.index.vectors.is_none());
    let main = index_ref_with_embedder(&ref_opts(&root, &store, "main", embed(None)), &loader).unwrap();
    assert!(!main.unchanged);
    assert_eq!(main.index.vectors.unwrap().embedded, 6);

    let feature = index_ref_with_embedder(&ref_opts(&root, &store, "feature", embed(None)), &loader).unwrap();
    let f = feature.index.vectors.unwrap();
    assert_eq!((f.embedded, f.cached), (1, 5));

    // Another commit with main's content: nothing to embed, one publication.
    let copy = index_ref_with_embedder(&ref_opts(&root, &store, "copy", embed(None)), &loader).unwrap();
    let c = copy.index.vectors.unwrap();
    assert_eq!((c.embedded, c.cached, c.publications), (0, 6, 1));
    assert_eq!(loader.loads.load(Ordering::SeqCst), 2);

    // An unchanged ref with vectors is not indexed again.
    let again = index_ref_with_embedder(&ref_opts(&root, &store, "copy", embed(None)), &loader).unwrap();
    assert!(again.unchanged);

    // ... unless another model is asked for: the ref switches like any
    // snapshot, serving its old vectors until the new ones are complete.
    let other = Hashing::new(48);
    let switched = index_ref_with_embedder(&ref_opts(&root, &store, "copy", embed(None)), &other).unwrap();
    assert!(!switched.unchanged);
    let v = switched.index.vectors.unwrap();
    assert_eq!((v.embedded, v.kept, v.publications, v.serving.as_deref()), (6, 6, 2, Some("hashing")));
    assert!(index_ref_with_embedder(&ref_opts(&root, &store, "copy", embed(None)), &other).unwrap().unchanged);
}

/// `cargo test -p rueca-index --test vectors -- --ignored --nocapture`:
/// the cost of opening this repository's segment with and without its
/// vectors (1024 dimensions, the hashing embedder standing in for the
/// model: sizes are what matter), and of the first dense use.
#[test]
#[ignore = "measurement"]
fn open_cost_on_this_repository() {
    use std::time::Instant;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (lex_store, vec_store) = (dir.path().join("lexical"), dir.path().join("vectors"));
    let lexical = index_worktree_with_embedder(&opts(&root, &lex_store, None), &[], &Hashing::new(1024)).unwrap();
    let hybrid = index_worktree_with_embedder(&opts(&root, &vec_store, embed(None)), &[], &Hashing::new(1024)).unwrap();
    let v = hybrid.vectors.clone().unwrap();
    let time = |store: &Path, id: &str| {
        let s = Store::open(store).unwrap();
        let mut best = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            let seg = s.open_segment(id).unwrap();
            best = best.min(t.elapsed().as_secs_f64() * 1e3);
            drop(seg);
        }
        best
    };
    let lex_ms = time(&lex_store, &lexical.segment.id);
    let vec_ms = time(&vec_store, &hybrid.segment.id);
    let seg = Store::open(&vec_store).unwrap().open_segment(&hybrid.segment.id).unwrap();
    let t = Instant::now();
    let vecs = seg.vectors().unwrap().unwrap();
    let verify_ms = t.elapsed().as_secs_f64() * 1e3;
    let q = vec![1.0 / 32.0; 1024];
    let t = Instant::now();
    let _ = vecs.top_n(&q, 100, |_| true);
    let scan_ms = t.elapsed().as_secs_f64() * 1e3;
    println!(
        "{} units × {} dims; segment {:.1} MB lexical, {:.1} MB with vectors; open {lex_ms:.1} ms lexical, \
         {vec_ms:.1} ms with vectors (lazy); first-use checksum {verify_ms:.1} ms; one scan {scan_ms:.1} ms",
        v.units,
        v.dims,
        lexical.segment.bytes as f64 / 1e6,
        hybrid.segment.bytes as f64 / 1e6,
    );
}

// ---------------------------------------------------------------------------
// Resumability, progress and publication (RFC 0007 §18.4)
// ---------------------------------------------------------------------------

/// What a [`Flaky`] embedder does on one of its `embed` calls.
#[derive(Clone, Copy, PartialEq)]
enum Fault {
    /// Dies as a killed process does: nothing after the call runs.
    Die,
    /// Returns an error.
    Fail,
    /// Asks the pass to stop, then embeds normally.
    Interrupt,
}

/// A hashing embedder that counts what it embeds and misbehaves on its
/// `at`-th call (1-based), across loads.
struct Flaky {
    dims: usize,
    /// Preset name; two models of a test differ by width and by name.
    name: &'static str,
    calls: Arc<AtomicUsize>,
    texts: Arc<AtomicUsize>,
    fault: Option<(usize, Fault)>,
    interrupt: Arc<AtomicBool>,
}

impl Flaky {
    fn new(fault: Option<(usize, Fault)>) -> Flaky {
        Flaky::model(64, "hashing", fault)
    }

    /// Another model: `dims` gives it its own embed key.
    fn model(dims: usize, name: &'static str, fault: Option<(usize, Fault)>) -> Flaky {
        Flaky { dims, name, calls: Arc::default(), texts: Arc::default(), fault, interrupt: Arc::default() }
    }

    fn hashing(&self, cfg: &EmbedConfig) -> HashingEmbedder {
        HashingEmbedder::new(self.dims, TEXT_BUILDER_VERSION, cfg.max_tokens).named(self.name)
    }

    fn texts(&self) -> usize {
        self.texts.load(Ordering::SeqCst)
    }
}

struct FlakyEmbedder {
    inner: HashingEmbedder,
    calls: Arc<AtomicUsize>,
    texts: Arc<AtomicUsize>,
    fault: Option<(usize, Fault)>,
    interrupt: Arc<AtomicBool>,
}

impl Embedder for FlakyEmbedder {
    fn model_key(&self) -> &rueca_embed::ModelKey {
        self.inner.model_key()
    }
    fn dims(&self) -> usize {
        self.inner.dims()
    }
    fn meta(&self) -> &ModelMeta {
        self.inner.meta()
    }
    fn token_count(&self, input: &rueca_embed::EmbedInput) -> usize {
        self.inner.token_count(input)
    }
    fn embed(&self, inputs: &[rueca_embed::EmbedInput]) -> rueca_embed::Result<Vec<Vec<f32>>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        match self.fault.filter(|(at, _)| *at == call).map(|(_, f)| f) {
            Some(Fault::Die) => panic!("killed"),
            Some(Fault::Fail) => return Err(rueca_embed::Error::Runtime("out of memory".into())),
            Some(Fault::Interrupt) => self.interrupt.store(true, Ordering::SeqCst),
            None => {}
        }
        self.texts.fetch_add(inputs.len(), Ordering::SeqCst);
        self.inner.embed(inputs)
    }
}

impl EmbedderLoader for Flaky {
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta> {
        Ok(self.hashing(cfg).meta().clone())
    }
    fn check(&self, _: &EmbedConfig) -> anyhow::Result<()> {
        Ok(())
    }
    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>> {
        Ok(Box::new(FlakyEmbedder {
            inner: self.hashing(cfg),
            calls: self.calls.clone(),
            texts: self.texts.clone(),
            fault: self.fault,
            interrupt: self.interrupt.clone(),
        }))
    }
}

/// `files` Python files of 100 functions each: `files × 100` units, so a
/// cold embed takes several batches of 256.
fn big_repo(root: &Path, files: usize) {
    for f in 0..files {
        let body: String = (0..100)
            .map(|i| format!("def handler_{f}_{i}(request):\n    return dispatch_{f}_{i}(request)\n\n"))
            .collect();
        write(root, &format!("pkg/mod_{f}.py"), &body);
    }
}

fn record(store: &Path, root: &Path) -> rueca_segment::progress::EmbedProgress {
    rueca_segment::progress::read_progress(store, &root.to_string_lossy()).expect("progress record")
}

fn registered_vectors(store: &Path) -> Option<(usize, usize)> {
    let s = Store::open(store).unwrap();
    let e = s.entries().unwrap().into_iter().next()?;
    let seg = s.open_segment(&e.segment_id).unwrap();
    seg.vectors().unwrap().map(|v| (v.len(), v.missing().len()))
}

/// A run killed mid-way resumes and embeds only what was missing: the
/// batches it appended are in the store cache.
#[test]
fn killed_run_embeds_only_what_is_missing_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 7);
    let o = opts(&root, &store, embed(None));

    // Killed during its third batch: two batches (512 texts) are durable.
    let killed = Flaky::new(Some((3, Fault::Die)));
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = index_worktree_with_embedder(&o, &[], &killed);
    }));
    assert!(died.is_err());
    assert_eq!(killed.texts(), 512);
    // The lexical segment of the cold run is what queries see meanwhile,
    // and the record still says `running`: a dead process cannot say more.
    assert_eq!(registered_vectors(&store), None);
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.units.total, p.units.cached, p.units.embedded), ("running", 700, 0, 512));
    // ... and reads as interrupted once it is stale and its process is gone.
    assert_eq!(p.effective_state(p.updated_at + 601, |_| false).as_str(), "interrupted");

    // The same command again: only the 188 missing texts are embedded.
    let resumed = Flaky::new(None);
    let r = index_worktree_with_embedder(&o, &[], &resumed).unwrap().vectors.unwrap();
    assert_eq!(resumed.texts(), 188);
    assert_eq!((r.units, r.cached, r.embedded, r.publications), (700, 512, 188, 2));
    assert_eq!(registered_vectors(&store), Some((700, 0)));
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.units.cached, p.units.embedded, p.eta_s), ("done", 512, 188, None));
    assert_eq!(p.tokens.remaining_est, 0);

    // A third run embeds nothing and never loads the model.
    let warm = Flaky::new(None);
    let w = index_worktree_with_embedder(&o, &[], &warm).unwrap().vectors.unwrap();
    assert_eq!((warm.texts(), w.cached, w.embedded, w.publications), (0, 700, 0, 1));
    assert_eq!(record(&store, &root).state.as_str(), "done");
}

/// An interruption (SIGINT / SIGTERM in the command line) finishes the
/// batch in flight, marks the record and fails; a failure is recorded too.
#[test]
fn interruption_and_failure_are_recorded_and_resumable() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 7);

    // The signal arrives during the first batch.
    let loader = Flaky::new(Some((1, Fault::Interrupt)));
    let mut cfg = embed(None).unwrap();
    cfg.hooks.interrupt = Some(loader.interrupt.clone());
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(cfg)), &[], &loader).unwrap_err();
    let stop = err.downcast_ref::<Interrupted>().expect("an interruption");
    assert_eq!((stop.embedded, stop.remaining), (256, 444));
    assert_eq!(loader.texts(), 256);
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.units.embedded, p.eta_s), ("interrupted", 256, None));

    // A failure on the next run's second batch: one more batch is kept.
    let failing = Flaky::new(Some((2, Fault::Fail)));
    let err = index_worktree_with_embedder(&opts(&root, &store, embed(None)), &[], &failing).unwrap_err();
    assert!(format!("{err:#}").contains("out of memory"), "{err:#}");
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.units.cached, p.units.embedded), ("failed", 256, 256));
    assert!(p.error.as_deref().unwrap().contains("out of memory"));

    // An interrupt flag already set stops before the model is loaded.
    let early = Flaky::new(None);
    early.interrupt.store(true, Ordering::SeqCst);
    let mut cfg = embed(None).unwrap();
    cfg.hooks.interrupt = Some(early.interrupt.clone());
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(cfg)), &[], &early).unwrap_err();
    assert_eq!(err.downcast_ref::<Interrupted>().map(|i| (i.embedded, i.remaining)), Some((0, 188)));
    assert_eq!(early.calls.load(Ordering::SeqCst), 0);

    // The rest.
    let rest = Flaky::new(None);
    let r = index_worktree_with_embedder(&opts(&root, &store, embed(None)), &[], &rest).unwrap().vectors.unwrap();
    assert_eq!((rest.texts(), r.cached, r.embedded), (188, 512, 188));
    assert_eq!(record(&store, &root).state.as_str(), "done");
}

/// The record after every batch: symbols, tokens, the windowed rate, and
/// an ETA from the third batch on.
#[test]
fn progress_is_reported_after_every_batch() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 10);
    let seen: Arc<Mutex<Vec<EmbedProgress>>> = Arc::default();
    let sink = seen.clone();
    let mut cfg = embed(None).unwrap();
    cfg.hooks.progress = Some(Arc::new(move |p: &EmbedProgress| sink.lock().unwrap().push(p.clone())));
    let loader = Flaky::new(None);
    index_worktree_with_embedder(&opts(&root, &store, Some(cfg)), &[], &loader).unwrap();
    let seen = seen.lock().unwrap();
    // The start, then 4 batches (256, 256, 256, 232).
    let embedded: Vec<u64> = seen.iter().map(|p| p.units.embedded).collect();
    assert_eq!(embedded, [0, 256, 512, 768, 1000]);
    assert!(seen.iter().all(|p| p.state.as_str() == "running" && p.units.total == 1000 && p.pid == std::process::id()));
    assert_eq!(seen[0].rate.tokens_per_s, 0.0);
    // No ETA before three batches; then one, and 0 when nothing is left.
    assert_eq!((seen[1].eta_s, seen[2].eta_s), (None, None));
    assert!(seen[3].eta_s.is_some() && seen[3].rate.tokens_per_s > 0.0);
    assert_eq!(seen[4].eta_s, Some(0));
    // Tokens done grow, the estimate of what is left shrinks to nothing.
    assert!(seen.windows(2).all(|w| w[0].tokens.done < w[1].tokens.done));
    assert!(seen.windows(2).all(|w| w[0].tokens.remaining_est > w[1].tokens.remaining_est));
    assert_eq!(seen[4].tokens.remaining_est, 0);
    // The estimate made before the first batch is within 2× of the truth.
    let (est, real) = (seen[0].tokens.remaining_est as f64, seen[4].tokens.done as f64);
    assert!(est > real / 2.0 && est < real * 2.0, "estimated {est}, embedded {real}");
    assert_eq!(record(&store, &root).state.as_str(), "done");
}

/// After a one-file change the first publication keeps the vectors that
/// exist (RFC 0007 §18.4, rule 2) instead of dropping to a lexical segment.
#[test]
fn a_change_keeps_the_existing_vectors_published() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 3);
    let o = opts(&root, &store, embed(None));

    // Cold: the snapshot had no vectors, so the first publication is lexical.
    let cold = index_worktree_with_embedder(&o, &[], &Flaky::new(None)).unwrap().vectors.unwrap();
    assert_eq!((cold.units, cold.embedded, cold.publications, cold.kept), (300, 300, 2, 0));

    // One file changes: 100 new texts. While they are embedded (here: the
    // embedder fails, so the run stops there), the registered segment has
    // the other 200 vectors and lists the 100 as missing.
    let body: String = (0..100).map(|i| format!("def handler_0_{i}(request):\n    return None\n\n")).collect();
    write(&root, "pkg/mod_0.py", &body);
    let failing = Flaky::new(Some((1, Fault::Fail)));
    let err = index_worktree_with_embedder(&o, &[], &failing).unwrap_err();
    assert!(format!("{err:#}").contains("the segment with the vectors that existed is published"), "{err:#}");
    assert_eq!(registered_vectors(&store), Some((200, 100)));

    // The same holds for a predecessor that is itself partly covered, and
    // the finished run reports what its first publication kept.
    let done = index_worktree_with_embedder(&o, &[], &Flaky::new(None)).unwrap().vectors.unwrap();
    assert_eq!((done.cached, done.embedded, done.publications, done.kept), (200, 100, 2, 200));
    assert_eq!(registered_vectors(&store), Some((300, 0)));
    // One segment in the store: the partly covered ones were replaced.
    assert_eq!(fs::read_dir(store.join("segments")).unwrap().count(), 1);

    // A non-required embedding that fails keeps the partly covered segment.
    write(&root, "pkg/mod_1.py", "def only_one(request):\n    return 1\n");
    let soft = EmbedConfig { required: false, ..embed(None).unwrap() };
    let failing = Flaky::new(Some((1, Fault::Fail)));
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(soft)), &[], &failing).unwrap();
    assert!(r.vectors.is_none());
    assert_eq!(registered_vectors(&store), Some((200, 1)));
    assert_eq!(record(&store, &root).state.as_str(), "failed");
}

// ---------------------------------------------------------------------------
// Switching models (RFC 0007 §18.5)
// ---------------------------------------------------------------------------

/// Preset, vectors and missing symbols of a registered segment.
type Served = (String, usize, usize);

/// What the registered segment serves: its preset, vectors and missing
/// symbols. Checks on the way that it holds **one** model: every vector key
/// is in the cache directory its `vectors.meta` names and in no other.
fn serving(store: &Path) -> Option<Served> {
    let s = Store::open(store).unwrap();
    let e = s.entries().unwrap().into_iter().next()?;
    let seg = s.open_segment(&e.segment_id).unwrap();
    let v = seg.vectors().unwrap()?;
    let keys: Vec<[u8; 32]> = (0..v.len()).map(|row| v.key(row)).collect();
    let root = rueca_segment::vcache::vector_root(store);
    for dir in fs::read_dir(&root).unwrap() {
        let name = dir.unwrap().file_name().to_string_lossy().into_owned();
        let cache = rueca_segment::vcache::VectorCache::open(&root, &name).unwrap().expect("a cache directory");
        let index = cache.index().unwrap();
        let found = keys.iter().filter(|k| index.get(k).is_some()).count();
        if name == v.meta().embed_key {
            assert_eq!(found, keys.len(), "every vector of the segment is its own model's");
            assert_eq!(cache.dims(), v.meta().max_dims);
        } else {
            assert_eq!(found, 0, "a segment of `{}` holds vectors of another model", v.meta().preset);
        }
    }
    Some((v.meta().preset.clone(), v.len(), v.missing().len()))
}

/// A progress sink that checks the registered segment after every batch
/// and records what it served.
fn watch(store: &Path) -> (rueca_index::ProgressSink, Arc<Mutex<Vec<Served>>>) {
    let seen: Arc<Mutex<Vec<Served>>> = Arc::default();
    let (store, log) = (store.to_path_buf(), seen.clone());
    let sink: rueca_index::ProgressSink = Arc::new(move |_: &EmbedProgress| {
        if let Some(s) = serving(&store) {
            log.lock().unwrap().push(s);
        }
    });
    (sink, seen)
}

fn with(name: &str, sink: Option<rueca_index::ProgressSink>) -> EmbedConfig {
    let mut cfg = EmbedConfig { preset: name.into(), ..EmbedConfig::default() };
    cfg.hooks.progress = sink;
    cfg
}

/// A preset change keeps answers on the old model until the new one is
/// complete; an interrupted switch resumes; no segment ever holds two
/// model keys (checked after every batch by [`serving`]).
#[test]
fn a_model_switch_serves_the_old_vectors_until_the_flip() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 7);

    // The snapshot is embedded with the first model.
    let old = Flaky::model(64, "old-model", None);
    let cold = index_worktree_with_embedder(&opts(&root, &store, Some(with("old-model", None))), &[], &old).unwrap();
    assert_eq!(cold.vectors.unwrap().embedded, 700);
    assert_eq!(serving(&store), Some(("old-model".into(), 700, 0)));

    // The deployer picks another model, and a file changed meanwhile: 100
    // symbols the old model never embedded. The switch is interrupted
    // during its second batch.
    let body: String = (0..100).map(|i| format!("def fresh_{i}(request):\n    return {i}\n\n")).collect();
    write(&root, "pkg/mod_0.py", &body);
    let new = Flaky::model(48, "new-model", Some((2, Fault::Interrupt)));
    let (sink, seen) = watch(&store);
    let mut cfg = with("new-model", Some(sink));
    cfg.hooks.interrupt = Some(new.interrupt.clone());
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(cfg)), &[], &new).unwrap_err();
    assert!(err.downcast_ref::<Interrupted>().is_some(), "{err:#}");
    assert!(format!("{err:#}").contains("the segment with the previous model's vectors is published"), "{err:#}");
    // Nothing was spent on the old model, and it is what queries get: its
    // 600 vectors of the symbols that still exist, the 100 new ones listed.
    assert_eq!((old.texts(), new.texts()), (700, 512));
    assert_eq!(serving(&store), Some(("old-model".into(), 600, 100)));
    assert!(seen.lock().unwrap().iter().all(|s| *s == ("old-model".to_string(), 600, 100)));
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.preset.as_str(), p.units.embedded), ("interrupted", "new-model", 512));
    let s = p.serving.expect("the record names the model still served");
    assert_eq!((s.preset.as_str(), s.units), ("old-model", 600));
    assert_ne!(p.embed_key, s.embed_key);

    // The same command resumes: only the 188 missing texts, then the flip.
    let new = Flaky::model(48, "new-model", None);
    let (sink, seen) = watch(&store);
    let done = index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", Some(sink)))), &[], &new)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!(new.texts(), 188);
    assert_eq!((done.cached, done.embedded, done.publications, done.kept), (512, 188, 2, 600));
    assert_eq!((done.serving.as_deref(), done.held), (Some("old-model"), false));
    // Until the last batch the old model answered; then the new one, whole.
    assert!(seen.lock().unwrap().iter().all(|s| s.0 == "old-model"));
    assert_eq!(serving(&store), Some(("new-model".into(), 700, 0)));
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.serving), ("done", None));

    // Switching back costs nothing while the old vectors are in the cache:
    // only the 100 symbols the old model never saw.
    let back = Flaky::model(64, "old-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(with("old-model", None))), &[], &back)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((back.texts(), r.cached, r.kept, r.serving.as_deref()), (100, 600, 700, Some("new-model")));
    assert_eq!(serving(&store), Some(("old-model".into(), 700, 0)));
}

/// A switch coverage below 1 publishes the new model's vectors as soon as
/// that share exists, for a switch and for a cold index, and again when
/// they are complete.
#[test]
fn a_switch_coverage_below_one_flips_early() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 7);
    let half = |name: &str, sink| EmbedConfig { switch_coverage: 0.5, ..with(name, sink) };

    // Cold: lexical, then partly covered at ≥ 50% (two batches: 512 of
    // 700), then complete.
    let old = Flaky::model(64, "old-model", None);
    let (sink, seen) = watch(&store);
    let cold = index_worktree_with_embedder(&opts(&root, &store, Some(half("old-model", Some(sink)))), &[], &old)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((cold.embedded, cold.publications, cold.kept), (700, 3, 0));
    // (Seen when the record drops what it served, and after the last batch.)
    assert_eq!(*seen.lock().unwrap(), vec![("old-model".to_string(), 512, 188); 2]);
    assert_eq!(serving(&store), Some(("old-model".into(), 700, 0)));

    // A switch: the old model until 50% of the new one exists.
    let new = Flaky::model(48, "new-model", None);
    let (sink, seen) = watch(&store);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(half("new-model", Some(sink)))), &[], &new)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((r.embedded, r.publications, r.kept, r.serving.as_deref()), (700, 3, 700, Some("old-model")));
    let (old_model, new_model) = (("old-model".to_string(), 700, 0), ("new-model".to_string(), 512, 188));
    // Seen at the start, after two batches, at the flip and after the last.
    let mut seen = seen.lock().unwrap().clone();
    seen.dedup();
    assert_eq!(seen, vec![old_model, new_model]);

    // A run that resumes above the threshold publishes what it has first.
    let third = Flaky::model(32, "third-model", Some((3, Fault::Fail)));
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(half("third-model", None))), &[], &third);
    assert!(err.is_err());
    assert_eq!(serving(&store), Some(("third-model".into(), 512, 188)));
    let third = Flaky::model(32, "third-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(half("third-model", None))), &[], &third)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((r.cached, r.embedded, r.publications, r.kept), (512, 188, 2, 512));

    // An out-of-range value is refused before anything is published.
    let bad = EmbedConfig { switch_coverage: 1.5, ..with("old-model", None) };
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(bad)), &[], &old).unwrap_err();
    assert!(format!("{err:#}").contains("the switch coverage (1.5) is outside 0..=1"), "{err:#}");
}

/// A held flip embeds the new model into the cache and keeps publishing
/// the old one: the caller (an organization) republishes later, at no
/// embedding cost.
#[test]
fn a_held_flip_embeds_without_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 3);
    let old = Flaky::model(64, "old-model", None);
    index_worktree_with_embedder(&opts(&root, &store, Some(with("old-model", None))), &[], &old).unwrap();

    let hold = |name: &str| EmbedConfig { flip: rueca_index::Flip::Hold, ..with(name, None) };
    let new = Flaky::model(48, "new-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(hold("new-model"))), &[], &new)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((r.embedded, r.publications, r.held, r.serving.as_deref()), (300, 1, true, Some("old-model")));
    assert_eq!(serving(&store), Some(("old-model".into(), 300, 0)));
    let p = record(&store, &root);
    assert_eq!((p.state.as_str(), p.serving.map(|s| s.preset)), ("done", Some("old-model".to_string())));

    // Held again with everything cached: nothing embedded, still the old one.
    let again = Flaky::model(48, "new-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(hold("new-model"))), &[], &again)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((again.texts(), r.held, r.publications), (0, true, 1));
    assert_eq!(serving(&store), Some(("old-model".into(), 300, 0)));

    // The flip itself: one publication, no model load.
    let flip = Flaky::model(48, "new-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", None))), &[], &flip)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((flip.texts(), r.cached, r.publications, r.held), (0, 300, 1, false));
    assert_eq!(serving(&store), Some(("new-model".into(), 300, 0)));
    assert_eq!(record(&store, &root).serving, None);

    // A snapshot that already serves the model is never held back.
    write(&root, "pkg/extra.py", "def one_more(request):\n    return 1\n");
    let same = Flaky::model(48, "new-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(hold("new-model"))), &[], &same)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((r.embedded, r.held, r.publications), (1, false, 2));
    assert_eq!(serving(&store), Some(("new-model".into(), 301, 0)));
}

/// When the old model's cache directory is gone (`rueca vectors gc`), a
/// switch has nothing to carry over: the snapshot is lexical until the
/// new model is complete.
#[test]
fn a_switch_without_the_old_cache_is_lexical_until_the_flip() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 3);
    let old = Flaky::model(64, "old-model", None);
    let cold = index_worktree_with_embedder(&opts(&root, &store, Some(with("old-model", None))), &[], &old).unwrap();
    fs::remove_dir_all(cold.vectors.unwrap().cache_dir).unwrap();

    let new = Flaky::model(48, "new-model", Some((1, Fault::Fail)));
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", None))), &[], &new).unwrap_err();
    assert!(format!("{err:#}").contains("the lexical segment is published"), "{err:#}");
    assert_eq!(registered_vectors(&store), None);
    let new = Flaky::model(48, "new-model", None);
    let r = index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", None))), &[], &new)
        .unwrap()
        .vectors
        .unwrap();
    assert_eq!((r.embedded, r.kept, r.serving), (300, 0, None));
}

/// `rueca vectors gc` (RFC 0007 §18.5, rule 6): a cache directory is kept
/// while a segment or a progress record names it, and for the grace
/// period after its last write.
#[test]
fn gc_deletes_only_unreferenced_directories_past_the_grace() {
    use rueca_index::vectors::gc::{GcAction, GcOptions, gc};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("big"), base.join("store"));
    big_repo(&root, 3);
    let now = GcOptions { grace: Duration::ZERO, ..GcOptions::default() };
    let actions = |opts: &GcOptions| -> Vec<(Option<String>, GcAction)> {
        gc(&store, opts).unwrap().dirs.into_iter().map(|d| (d.preset, d.action)).collect()
    };
    // Nothing indexed, nothing to do.
    assert!(gc(&store, &now).unwrap().dirs.is_empty());

    let old = Flaky::model(64, "old-model", None);
    index_worktree_with_embedder(&opts(&root, &store, Some(with("old-model", None))), &[], &old).unwrap();
    assert_eq!(actions(&now), [(Some("old-model".to_string()), GcAction::Referenced)]);

    // A switch that stops half-way: the segment serves the old model, and
    // the progress record keeps the new one's directory, which no segment
    // names yet.
    let new = Flaky::model(48, "new-model", Some((2, Fault::Fail)));
    assert!(index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", None))), &[], &new).is_err());
    let mut during = actions(&now);
    during.sort();
    assert_eq!(
        during,
        [(Some("new-model".to_string()), GcAction::Referenced), (Some("old-model".to_string()), GcAction::Referenced)]
    );

    // After the flip the old directory is unreferenced: kept for the
    // grace period, reported by a dry run, then deleted.
    let new = Flaky::model(48, "new-model", None);
    index_worktree_with_embedder(&opts(&root, &store, Some(with("new-model", None))), &[], &new).unwrap();
    let mut default = actions(&GcOptions::default());
    default.sort();
    assert_eq!(default, [(None, GcAction::WithinGrace), (Some("new-model".to_string()), GcAction::Referenced)]);
    let dry = gc(&store, &GcOptions { dry_run: true, ..now.clone() }).unwrap();
    assert!(dry.freed_bytes > 0 && dry.dirs.iter().any(|d| d.action == GcAction::Removed));
    assert_eq!(fs::read_dir(store.join("vectors")).unwrap().count(), 2, "a dry run deletes nothing");
    let done = gc(&store, &now).unwrap();
    assert_eq!(done.freed_bytes, dry.freed_bytes);
    assert_eq!(fs::read_dir(store.join("vectors")).unwrap().count(), 1);
    assert_eq!(serving(&store), Some(("new-model".into(), 300, 0)));
    // A key that names nothing is an error; one that is in use is kept.
    assert!(gc(&store, &GcOptions { keys: vec!["zz".into()], ..now.clone() }).is_err());
    let key = fs::read_dir(store.join("vectors")).unwrap().next().unwrap().unwrap().file_name();
    let named = GcOptions { keys: vec![key.to_string_lossy()[..8].to_string()], ..now.clone() };
    assert_eq!(actions(&named), [(Some("new-model".to_string()), GcAction::Referenced)]);
}

fn endpoint() -> rueca_embed::EndpointConfig {
    rueca_embed::EndpointConfig {
        url: "http://gpu-box.internal:8080/v1".into(),
        model: "qwen3".into(),
        key: Some("token".into()),
        backoff: Default::default(),
    }
}

/// An accelerator endpoint sends code out of the process: without
/// `allow_remote` the run is refused before anything is read, published or
/// loaded, and the message names the variable and the key.
#[test]
fn an_endpoint_without_allow_remote_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let (root, store) = (base.join("app-repo"), base.join("store"));
    repo(&root);
    let loader = Hashing::new(64);
    let cfg = EmbedConfig {
        endpoint: Some(endpoint()),
        allow_remote_file: "/store/rueca.toml".into(),
        ..embed(None).unwrap()
    };
    assert!(!cfg.allow_remote, "false by default");
    let err = index_worktree_with_embedder(&opts(&root, &store, Some(cfg.clone())), &[], &loader).unwrap_err();
    assert!(matches!(err.downcast_ref::<rueca_embed::Error>(), Some(rueca_embed::Error::RemoteNotAllowed(_))));
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "RUECA_EMBED_ENDPOINT would send the text of every embedded symbol to http://gpu-box.internal:8080"
        ),
        "{text}"
    );
    assert!(text.contains("`[retrieval] allow_remote = true` in /store/rueca.toml"), "{text}");
    assert!(!text.contains("token"), "the bearer token is never printed: {text}");
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
    assert!(Store::open(&store).map(|s| s.entries().unwrap().is_empty()).unwrap_or(true), "nothing was published");
    // The endpoint is not part of what a configuration serializes.
    assert!(!serde_json::to_string(&cfg).unwrap().contains("gpu-box"));

    // Allowed: the run goes on (this loader stands in for the endpoint).
    let allowed = EmbedConfig { allow_remote: true, ..cfg };
    let report = index_worktree_with_embedder(&opts(&root, &store, Some(allowed)), &[], &loader).unwrap();
    assert_eq!(report.vectors.unwrap().embedded, 6);
}
