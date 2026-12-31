//! The vectors pass of `rueca index --embed` (RFC 0007 §5.6).
//!
//! 1. **Units and texts.** Every callable, type and Markdown section with
//!    a file ([`text::unit_kind`]) gets its canonical text ([`text`]) and a
//!    vector key, BLAKE3(embed key ‖ text) (`rueca_embed::VectorKey`).
//! 2. **Cache lookup** in the store vector cache
//!    (`rueca_segment::vcache`, `<store>/vectors/<embed key>/`).
//! 3. **Publication** (RFC 0007 §18.4: publish the best vectors that
//!    exist, then the target's). When every key hits, the segment is
//!    written once with its `vectors.*` components. Otherwise a first
//!    segment is published and registered, the misses are embedded in
//!    fixed-size batches ordered by key, each batch appended to the cache
//!    as it finishes, and the segment is published again: a copy of the
//!    bundle plus the vectors under a new segment id, registered in its
//!    place (`Store::republish_with_vectors`). The first segment is
//!    - **lexical** when the snapshot it replaces had no vectors of this
//!      model (a cold embed: queries stay lexical meanwhile);
//!    - **partly covered** when it had: it carries the cached vectors of
//!      the unchanged symbols and lists the others as missing, so queries
//!      stay hybrid while the changed symbols are embedded.
//! 4. **Resuming** is running the same command: a batch is durable once
//!    appended, so a run that was killed, interrupted or failed embeds only
//!    what is still missing. [`EmbedHooks::interrupt`] stops the pass
//!    between batches ([`Interrupted`]).
//! 5. **Progress.** The pass keeps the entry's progress record
//!    (`rueca_segment::progress`, `<store>/progress/embed-<entry>.json`)
//!    up to date after every batch: symbols, tokens, a windowed rate and an
//!    ETA ([`progress::RateEstimator`]).
//!
//! The model is loaded only when something must be embedded: a re-index of
//! an unchanged tree embeds nothing and never loads it. Vectors are cached
//! at the model's full width in `f16`; the segment stores `dims`
//! components (Matryoshka truncation, re-normalized) as int8.

pub mod progress;
pub mod text;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Context;
use rayon::prelude::*;
use rueca_embed::{EmbedInput, EmbedOptions, Embedder, ModelKey, ModelMeta, VectorEncoding, VectorKey};
use rueca_model::{EdgeKind, FileEntry, Label, Node, ResolvedGraph};
use rueca_segment::progress::{EmbedProgress, EmbedState};
use rueca_segment::vcache::{CacheIndex, VectorCache, vector_root};
use rueca_segment::{VectorsMeta, VectorsWrite};
use tracing::{info, warn};

pub use text::{TEXT_BUILDER_VERSION, UnitKind, canonical_text, unit_kind};

/// Texts embedded per call (and appended to the cache per batch).
const BATCH_UNITS: usize = 256;
/// Rows read back from the cache at a time while writing the segment.
const READ_ROWS: usize = 2048;

/// How `rueca index` embeds (RFC 0007 §8.3).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EmbedConfig {
    /// Preset (`rueca models list`).
    pub preset: String,
    /// Width stored in the segment; `None` = the model's full width.
    pub dims: Option<usize>,
    /// Token budget per text.
    pub max_tokens: usize,
    /// Tokens per batch.
    pub batch_tokens: usize,
    /// Worker threads; `None` = the runtime's default.
    pub threads: Option<usize>,
    /// Run on the CPU even with a GPU backend.
    pub cpu: bool,
    /// Missing weights or a failing model is an error (the default, and
    /// what `rueca index` uses: embedding is always an explicit request
    /// there). Otherwise the run warns and stays lexical.
    pub required: bool,
    /// Niceness added to the process before the model is loaded (RFC 0007
    /// §18.3); 0 leaves the priority alone. Only a process that exists to
    /// index sets it: the change is for the whole process and is not
    /// undone.
    #[serde(default)]
    pub nice: i32,
    /// Interruption and progress reporting; not part of the configuration.
    #[serde(skip)]
    pub hooks: EmbedHooks,
}

/// What the caller of a vectors pass plugs into it. Two configurations
/// that differ only here are equal.
#[derive(Clone, Default)]
pub struct EmbedHooks {
    /// Set to stop the pass: it finishes the batch in flight, marks its
    /// progress record `interrupted` and fails with [`Interrupted`].
    pub interrupt: Option<Arc<AtomicBool>>,
    /// Called with the progress record each time it is written.
    pub progress: Option<ProgressSink>,
}

/// A callback that receives the progress record each time it is written.
pub type ProgressSink = Arc<dyn Fn(&EmbedProgress) + Send + Sync>;

impl std::fmt::Debug for EmbedHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbedHooks")
            .field("interrupt", &self.interrupt.is_some())
            .field("progress", &self.progress.is_some())
            .finish()
    }
}

impl PartialEq for EmbedHooks {
    fn eq(&self, _: &EmbedHooks) -> bool {
        true
    }
}

/// The vectors pass was stopped through [`EmbedHooks::interrupt`]. What it
/// embedded is in the store cache; running the same command resumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted {
    /// Vectors this pass embedded before it stopped.
    pub embedded: u64,
    /// Vectors still missing.
    pub remaining: u64,
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "embedding interrupted: {} vectors saved by this run, {} to go; run the same command to resume",
            self.embedded, self.remaining
        )
    }
}

impl std::error::Error for Interrupted {}

impl Default for EmbedConfig {
    fn default() -> Self {
        EmbedConfig {
            preset: rueca_embed::DEFAULT_PRESET.to_string(),
            dims: None,
            max_tokens: rueca_embed::DEFAULT_MAX_TOKENS,
            batch_tokens: rueca_embed::DEFAULT_BATCH_TOKENS,
            threads: None,
            cpu: false,
            required: true,
            nice: 0,
            hooks: EmbedHooks::default(),
        }
    }
}

impl EmbedConfig {
    /// The embedder options: full width (the cache's), the canonical text
    /// version.
    pub fn options(&self) -> EmbedOptions {
        EmbedOptions {
            dims: None,
            max_tokens: self.max_tokens,
            query_max_tokens: None,
            batch_tokens: self.batch_tokens,
            threads: self.threads,
            cpu: self.cpu,
            query_instruction: None,
            text_builder_version: TEXT_BUILDER_VERSION,
        }
    }
}

/// Where the indexer gets its embedder; tests inject a deterministic one.
pub trait EmbedderLoader: Sync {
    /// The model record, without loading the model.
    ///
    /// # Errors
    ///
    /// Unknown preset or invalid options.
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta>;
    /// Whether the weights are at hand (the error names `rueca models pull`).
    ///
    /// # Errors
    ///
    /// Missing or mismatched weights.
    fn check(&self, cfg: &EmbedConfig) -> anyhow::Result<()>;
    /// Loads the model.
    ///
    /// # Errors
    ///
    /// Missing weights or runtime failures.
    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>>;
}

/// The presets of `rueca-embed`, weights from the store's model cache.
#[derive(Debug, Clone)]
pub struct PresetLoader {
    /// The store (its `models/`, or `$RUECA_MODEL_DIR`).
    pub store: PathBuf,
}

impl EmbedderLoader for PresetLoader {
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta> {
        Ok(rueca_embed::backend::describe(rueca_embed::preset(&cfg.preset)?, &cfg.options())?)
    }

    fn check(&self, cfg: &EmbedConfig) -> anyhow::Result<()> {
        let preset = rueca_embed::preset(&cfg.preset)?;
        rueca_embed::ModelCache::for_store(&self.store).resolve(preset)?;
        Ok(())
    }

    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>> {
        let preset = rueca_embed::preset(&cfg.preset)?;
        let cache = rueca_embed::ModelCache::for_store(&self.store);
        Ok(rueca_embed::backend::load(&cache, preset, &cfg.options())?)
    }
}

/// What the vectors pass did (`IndexReport::vectors`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct VectorsReport {
    /// Preset.
    pub preset: String,
    /// Model key of the segment's vectors (embed key, `dims`, `i8`).
    pub model_key: String,
    /// Width stored in the segment.
    pub dims: usize,
    /// Symbols with a vector.
    pub units: u64,
    /// Vectors found in the store cache.
    pub cached: u64,
    /// Vectors embedded by this run.
    pub embedded: u64,
    /// Tokens embedded by this run.
    pub tokens: u64,
    /// Time spent embedding (model load included).
    pub embed_ms: u64,
    /// Segment publications: 1 when every vector was cached, else 2 (a
    /// lexical or partly covered segment first, then every vector).
    pub publications: u32,
    /// Vectors the first of two publications carried: 0 when it was
    /// lexical, the cached ones when the replaced snapshot had vectors of
    /// this model (RFC 0007 §18.4).
    #[serde(default)]
    pub kept: u64,
    /// The store vector cache directory.
    pub cache_dir: String,
}

/// One symbol to embed.
struct Unit {
    node: u32,
    key: [u8; 32],
    text: String,
}

/// The pass between the lexical write and the vector publication.
pub(crate) struct Pass {
    cfg: EmbedConfig,
    meta: ModelMeta,
    dims: usize,
    units: Vec<Unit>,
    cache: VectorCache,
    index: CacheIndex,
    misses: Vec<usize>,
    report: VectorsReport,
    store: PathBuf,
    /// The catalog entry's root: names the progress record.
    root: String,
    /// The snapshot being replaced has vectors of this model.
    keep: bool,
}

impl Pass {
    /// Texts, keys and the cache lookup; reads each file with units once
    /// through `content`.
    pub(crate) fn prepare(
        graph: &ResolvedGraph,
        content: &(dyn Fn(&FileEntry) -> anyhow::Result<Vec<u8>> + Sync),
        cfg: &EmbedConfig,
        loader: &dyn EmbedderLoader,
        store: &Path,
        entry_root: &str,
    ) -> anyhow::Result<Pass> {
        let meta = loader.describe(cfg)?;
        let dims = cfg.dims.unwrap_or(meta.max_dims);
        anyhow::ensure!(
            (1..=meta.max_dims).contains(&dims) && meta.dims == meta.max_dims,
            "`dims` = {dims} is outside 1..={} for `{}`",
            meta.max_dims,
            cfg.preset
        );
        let mut units = build_units(graph, content, &meta)?;
        units.sort_by_key(|u| u.node);
        let root = vector_root(store);
        let cache = VectorCache::create(&root, &meta.embed_key.to_string(), meta.dims)
            .with_context(|| format!("opening the vector cache under {}", root.display()))?;
        let index = cache.index()?;
        let misses: Vec<usize> = (0..units.len()).filter(|&i| index.get(&units[i].key).is_none()).collect();
        let report = VectorsReport {
            preset: meta.preset.clone(),
            model_key: ModelKey::new(&meta.embed_key, dims, VectorEncoding::I8).to_string(),
            dims,
            units: units.len() as u64,
            cached: (units.len() - misses.len()) as u64,
            cache_dir: cache.dir().display().to_string(),
            ..VectorsReport::default()
        };
        info!(
            preset = %meta.preset,
            units = units.len(),
            cached = report.cached,
            to_embed = misses.len(),
            "vectors: cache lookup"
        );
        let keep = predecessor_has_vectors(store, entry_root, &meta.embed_key.to_string());
        Ok(Pass {
            cfg: cfg.clone(),
            meta,
            dims,
            units,
            cache,
            index,
            misses,
            report,
            store: store.to_path_buf(),
            root: entry_root.to_string(),
            keep,
        })
    }

    /// Whether the first publication carries the cached vectors (RFC 0007
    /// §18.4, rule 2): some are cached and the snapshot being replaced
    /// already answers with vectors of this model.
    pub(crate) fn keeps_vectors(&self) -> bool {
        self.keep && self.misses.len() < self.units.len()
    }

    /// Whether a failure is an error (`--embed`) rather than a warning.
    pub(crate) fn required(&self) -> bool {
        self.cfg.required
    }

    /// Whether every unit's vector is in the cache.
    pub(crate) fn all_cached(&self) -> bool {
        self.misses.is_empty()
    }

    /// Loads the model and embeds the misses in batches ordered by key,
    /// appending each batch to the cache and rewriting the progress record.
    /// An error leaves the record `failed`, an interruption `interrupted`
    /// ([`Interrupted`]); either way the batches appended stay.
    pub(crate) fn embed_misses(&mut self, loader: &dyn EmbedderLoader) -> anyhow::Result<()> {
        if self.misses.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        let mut order = self.misses.clone();
        order.sort_by_key(|&i| self.units[i].key);
        let chars: Vec<u64> = order.iter().map(|&i| self.units[i].text.len() as u64).collect();
        let mut tracker = progress::Tracker::start(
            &self.store,
            progress::Start {
                root: &self.root,
                meta: &self.meta,
                model_key: &self.report.model_key,
                total: self.units.len() as u64,
                cached: self.report.cached,
            },
            chars,
            self.cfg.hooks.progress.clone(),
        );
        let result = self.embed_batches(loader, &order, &mut tracker);
        self.report.embedded = tracker.embedded();
        self.report.tokens = tracker.tokens();
        self.report.embed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(()) => {
                self.index = self.cache.index()?;
                self.misses.clear();
                Ok(())
            }
            Err(e) => {
                match e.downcast_ref::<Interrupted>() {
                    Some(_) => tracker.finish(EmbedState::Interrupted, None),
                    None => tracker.finish(EmbedState::Failed, Some(format!("{e:#}"))),
                }
                Err(e)
            }
        }
    }

    fn embed_batches(
        &self,
        loader: &dyn EmbedderLoader,
        order: &[usize],
        tracker: &mut progress::Tracker,
    ) -> anyhow::Result<()> {
        let interrupted = || self.cfg.hooks.interrupt.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
        let stop = |tracker: &progress::Tracker| Interrupted {
            embedded: tracker.embedded(),
            remaining: order.len() as u64 - tracker.embedded(),
        };
        if interrupted() {
            return Err(stop(tracker).into());
        }
        match rueca_embed::budget::lower_priority(self.cfg.nice) {
            Ok(Some(nice)) => info!(nice, "vectors: process priority lowered"),
            Ok(None) => {}
            Err(e) => warn!("vectors: cannot lower the process priority: {e}"),
        }
        let embedder = loader.load(&self.cfg)?;
        anyhow::ensure!(
            embedder.meta().embed_key == self.meta.embed_key && embedder.dims() == self.cache.dims(),
            "the loaded model does not match its record (embed key or width)"
        );
        for batch in order.chunks(BATCH_UNITS) {
            if interrupted() {
                return Err(stop(tracker).into());
            }
            let t = Instant::now();
            let inputs: Vec<EmbedInput> =
                batch.iter().map(|&i| EmbedInput::document(self.units[i].text.clone())).collect();
            let counts: Vec<u64> = inputs.iter().map(|i| embedder.token_count(i) as u64).collect();
            let vectors = embedder.embed(&inputs)?;
            let secs = t.elapsed().as_secs_f64();
            let entries: Vec<([u8; 32], &[f32])> =
                batch.iter().zip(&vectors).map(|(&i, v)| (self.units[i].key, v.as_slice())).collect();
            self.cache.append(&entries)?;
            let p = tracker.batch(&counts, secs);
            info!(
                embedded = p.units.embedded,
                of = order.len(),
                cached = p.units.cached,
                coverage = (p.coverage() * 1000.0).round() / 1000.0,
                tokens_per_sec = p.rate.tokens_per_s.round(),
                eta_s = p.eta_s,
                "vectors: embedding"
            );
        }
        Ok(())
    }

    /// Marks the progress record `failed`: something after the embedding
    /// (reading the cache back, the publication) went wrong.
    pub(crate) fn mark_failed(&self, error: &anyhow::Error) {
        if error.downcast_ref::<Interrupted>().is_some() {
            return;
        }
        if let Some(mut p) = rueca_segment::progress::read_progress(&self.store, &self.root)
            && p.state != EmbedState::Failed
        {
            p.state = EmbedState::Failed;
            p.error = Some(format!("{error:#}"));
            p.eta_s = None;
            p.updated_at = rueca_segment::progress::unix_now();
            let _ = rueca_segment::progress::write_progress(&self.store, &p);
        }
    }

    /// The segment's vectors, read back from the cache. With `partial`,
    /// units the cache lacks are listed as missing (a partly covered
    /// segment); without it they are an error.
    pub(crate) fn build(&self, partial: bool) -> anyhow::Result<VectorsWrite> {
        let mut out = VectorsWrite::new(self.vectors_meta()?);
        let located: Vec<(&Unit, (u8, u32))> =
            self.units.iter().filter_map(|u| self.index.get(&u.key).map(|loc| (u, loc))).collect();
        anyhow::ensure!(partial || located.len() == self.units.len(), "vector cache lost entries while indexing");
        for u in self.units.iter().filter(|u| self.index.get(&u.key).is_none()) {
            out.push_missing(u.node)?;
        }
        for chunk in located.chunks(READ_ROWS) {
            let locs: Vec<(u8, u32)> = chunk.iter().map(|(_, l)| *l).collect();
            let rows = self.cache.read_located(&locs)?;
            for ((u, _), row) in chunk.iter().zip(&rows) {
                out.push(u.node, u.key, row)?;
            }
        }
        Ok(out)
    }

    /// `vectors.meta`: the model record with the segment's width, model key
    /// and the embedded labels.
    fn vectors_meta(&self) -> anyhow::Result<VectorsMeta> {
        let serde_json::Value::Object(mut extra) = serde_json::to_value(&self.meta)? else {
            anyhow::bail!("model record is not an object");
        };
        for k in [
            "preset",
            "embed_key",
            "model_key",
            "model_sha256",
            "dims",
            "max_dims",
            "encoding",
            "text_builder_version",
            "token_budget",
        ] {
            extra.remove(k);
        }
        let labels: Vec<&str> = Label::ALL.iter().filter(|l| unit_kind(**l).is_some()).map(|l| l.as_str()).collect();
        extra.insert("labels".into(), serde_json::json!(labels));
        Ok(VectorsMeta {
            preset: self.meta.preset.clone(),
            embed_key: self.meta.embed_key.to_string(),
            model_key: self.report.model_key.clone(),
            model_sha256: self.meta.model_sha256.clone(),
            dims: self.dims,
            max_dims: self.meta.max_dims,
            encoding: "i8".into(),
            rows: 0,
            text_builder_version: self.meta.text_builder_version,
            token_budget: self.meta.token_budget,
            extra,
        })
    }

    /// The report, with the number of publications and the vectors the
    /// first of two carried. The snapshot is fully covered: the entry's
    /// progress record, if it has one, says `done`.
    pub(crate) fn finish(mut self, publications: u32, kept: u64) -> VectorsReport {
        self.report.publications = publications;
        self.report.kept = kept;
        progress::mark_done(&self.store, &self.root, self.units.len() as u64, self.report.embedded);
        self.report
    }
}

/// Whether the catalog entry of `root` points at a segment with vectors of
/// `embed_key` (any error reads as "no": the first publication is lexical).
fn predecessor_has_vectors(store: &Path, root: &str, embed_key: &str) -> bool {
    let Ok(st) = rueca_segment::Store::open(store) else { return false };
    let Ok(entries) = st.entries() else { return false };
    entries
        .iter()
        .find(|e| e.root == root)
        .and_then(|e| st.open_segment(&e.segment_id).ok())
        .and_then(|seg| seg.vectors_meta().map(|m| m.embed_key == embed_key && m.rows > 0))
        .unwrap_or(false)
}

/// Every unit of the graph with its canonical text and key, file by file.
fn build_units(
    graph: &ResolvedGraph,
    content: &(dyn Fn(&FileEntry) -> anyhow::Result<Vec<u8>> + Sync),
    meta: &ModelMeta,
) -> anyhow::Result<Vec<Unit>> {
    let mut by_file: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (i, n) in graph.nodes.iter().enumerate() {
        if let (Some(_), Some(f), Some(_)) = (unit_kind(n.label), n.file, n.span) {
            by_file.entry(f).or_default().push(i as u32);
        }
    }
    let members = type_members(graph);
    let files: Vec<(u32, Vec<u32>)> = by_file.into_iter().collect();
    let per_file: Vec<anyhow::Result<Vec<Unit>>> = files
        .par_iter()
        .map(|(f, nodes)| {
            let file = &graph.files[*f as usize];
            let bytes = content(file).with_context(|| format!("reading {} for its vectors", file.path))?;
            Ok(nodes
                .iter()
                .map(|&n| {
                    let node = &graph.nodes[n as usize];
                    let ms: Vec<&Node> = members
                        .get(&n)
                        .map_or_else(Vec::new, |v| v.iter().map(|&m| &graph.nodes[m as usize]).collect());
                    let text = canonical_text(node, &file.path, &bytes, &ms, meta.token_budget);
                    let key = *VectorKey::new(&meta.embed_key, &text).as_bytes();
                    Unit { node: n, key, text }
                })
                .collect())
        })
        .collect();
    let mut units = Vec::new();
    for r in per_file {
        units.extend(r?);
    }
    Ok(units)
}

/// Children defined by each type node (`DEFINES` edges).
fn type_members(graph: &ResolvedGraph) -> HashMap<u32, Vec<u32>> {
    let mut out: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in &graph.edges {
        let src = &graph.nodes[e.src as usize];
        if e.kind == EdgeKind::Defines && unit_kind(src.label) == Some(UnitKind::Type) && e.src != e.dst {
            out.entry(e.src).or_default().push(e.dst);
        }
    }
    out
}
