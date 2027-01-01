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
//! 6. **Switching models** (RFC 0007 §18.5). The *target* is the configured
//!    model; the *serving* model is the one in the registered segment's
//!    `vectors.meta`. When they differ, the first publication carries the
//!    serving model's cached vectors for the symbols that still exist
//!    (no work is spent on that model; new symbols are listed as missing),
//!    the target's vectors accumulate in their own cache directory, and
//!    the snapshot flips to the target once its coverage reaches
//!    [`EmbedConfig::switch_coverage`] (1.0 by default: complete). A
//!    segment has one `vectors.meta`, so it never mixes two models. With
//!    [`Flip::Hold`] the pass embeds the target and leaves the flip to its
//!    caller: an organization republishes its members together.
//!
//! The model is loaded only when something must be embedded: a re-index of
//! an unchanged tree embeds nothing and never loads it. Vectors are cached
//! at the model's full width in `f16`; the segment stores `dims`
//! components (Matryoshka truncation, re-normalized) as int8.

pub mod gc;
pub mod progress;
/// The canonical text builder, which lives in `rueca-segment` so that a
/// query can rebuild a symbol's text (the reranker stage).
pub use rueca_segment::canonical as text;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::Context;
use rayon::prelude::*;
use rueca_embed::{EmbedInput, EmbedKey, EmbedOptions, Embedder, ModelKey, ModelMeta, VectorEncoding, VectorKey};
use rueca_model::{EdgeKind, FileEntry, Label, Node, ResolvedGraph};
use rueca_segment::progress::{EmbedProgress, EmbedState, Serving};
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
    /// A GPU backend was asked for by name: one that does not initialize
    /// is an error, not a CPU run (RFC 0007 §18.2).
    #[serde(default)]
    pub require_gpu: bool,
    /// Share of a snapshot's symbols the configured model must cover
    /// before its vectors are published in place of nothing, or of another
    /// model's (`RUECA_EMBED_SWITCH_COVERAGE`, RFC 0007 §18.5). 1.0, the
    /// default, publishes them when they are complete. A snapshot that
    /// already serves this model is not held back by it.
    #[serde(default = "complete")]
    pub switch_coverage: f64,
    /// Who decides when the snapshot flips to this model.
    #[serde(default)]
    pub flip: Flip,
    /// The accelerator endpoint that embeds the documents in place of the
    /// local runtime (`RUECA_EMBED_ENDPOINT`, RFC 0007 §18.6). It holds a
    /// token, so it is never serialized.
    #[serde(skip)]
    pub endpoint: Option<rueca_embed::EndpointConfig>,
    /// Whether code may leave the process (`[retrieval] allow_remote`):
    /// without it, a configuration that sends any out is refused before
    /// the run starts ([`EmbedConfig::remote_gate`]).
    #[serde(default)]
    pub allow_remote: bool,
    /// The file whose `allow_remote` was read, for the refusal's message.
    #[serde(default)]
    pub allow_remote_file: String,
    /// Interruption and progress reporting; not part of the configuration.
    #[serde(skip)]
    pub hooks: EmbedHooks,
}

fn complete() -> f64 {
    1.0
}

/// Who publishes the configured model's vectors of a snapshot that serves
/// another model, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Flip {
    /// The pass, once coverage reaches [`EmbedConfig::switch_coverage`].
    #[default]
    Auto,
    /// The caller: the pass embeds into the cache and keeps publishing
    /// what the snapshot served ([`VectorsReport::held`]). An organization
    /// embeds every member this way, then republishes them all, so no
    /// answer mixes two models (RFC 0007 §18.5, rule 7).
    Hold,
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
            require_gpu: false,
            switch_coverage: 1.0,
            flip: Flip::Auto,
            endpoint: None,
            allow_remote: false,
            allow_remote_file: String::new(),
            hooks: EmbedHooks::default(),
        }
    }
}

impl EmbedConfig {
    /// Refuses a configuration that sends code out of the process (an
    /// accelerator endpoint, a `remote:` provider preset) unless
    /// `allow_remote` is set (RFC 0007 §3.5, §18.6).
    ///
    /// # Errors
    ///
    /// [`rueca_embed::Error::RemoteNotAllowed`], naming the variable and
    /// the key.
    pub fn remote_gate(&self) -> rueca_embed::Result<()> {
        let file = match self.allow_remote_file.as_str() {
            "" => "the store's rueca.toml",
            f => f,
        };
        if rueca_embed::is_remote_preset(&self.preset) {
            let spec = rueca_embed::provider::RemoteSpec::embedder(&self.preset)?;
            let asked_by = format!("the preset `{}`", self.preset);
            let what = rueca_embed::RemoteUse { asked_by: &asked_by, sends: &spec.sends(), file };
            rueca_embed::remote_gate(self.allow_remote, what)?;
        }
        if let Some(e) = &self.endpoint {
            let sends = format!("the text of every embedded symbol to {}", e.origin());
            let asked_by = rueca_embed::endpoint::EMBED_ENDPOINT_ENV;
            rueca_embed::remote_gate(self.allow_remote, rueca_embed::RemoteUse { asked_by, sends: &sends, file })?;
        }
        Ok(())
    }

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
            require_gpu: self.require_gpu,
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

impl PresetLoader {
    /// The catalogue entry of `cfg`: a built-in preset or a custom model
    /// declared by environment, which must be an embedder.
    fn preset(cfg: &EmbedConfig) -> anyhow::Result<&'static rueca_embed::Preset> {
        Ok(rueca_embed::catalogue()?.embedder(&cfg.preset)?)
    }

    /// A provider preset has no local weights, so an accelerator endpoint
    /// has nothing to stand in for.
    fn provider(cfg: &EmbedConfig) -> anyhow::Result<bool> {
        let remote = rueca_embed::is_remote_preset(&cfg.preset);
        anyhow::ensure!(
            !(remote && cfg.endpoint.is_some()),
            "{} is set with the provider preset `{}`: an accelerator endpoint serves a model the catalogue has as a \
             file; unset one of them",
            rueca_embed::endpoint::EMBED_ENDPOINT_ENV,
            cfg.preset
        );
        Ok(remote)
    }
}

impl EmbedderLoader for PresetLoader {
    fn describe(&self, cfg: &EmbedConfig) -> anyhow::Result<ModelMeta> {
        if Self::provider(cfg)? {
            return Ok(rueca_embed::backend::describe_named(&cfg.preset, &cfg.options())?);
        }
        let meta = rueca_embed::backend::describe(Self::preset(cfg)?, &cfg.options())?;
        Ok(match &cfg.endpoint {
            Some(e) => rueca_embed::endpoint::endpoint_meta(meta, e),
            None => meta,
        })
    }

    fn check(&self, cfg: &EmbedConfig) -> anyhow::Result<()> {
        rueca_embed::backend::check_named(&rueca_embed::ModelCache::for_store(&self.store), &cfg.preset)?;
        Ok(())
    }

    /// With an accelerator endpoint the local file is still loaded: it
    /// embeds the probe's texts, decides what a token budget keeps, and is
    /// what queries use. The endpoint is refused unless the probe passes.
    fn load(&self, cfg: &EmbedConfig) -> anyhow::Result<Box<dyn Embedder>> {
        cfg.remote_gate()?;
        let cache = rueca_embed::ModelCache::for_store(&self.store);
        if Self::provider(cfg)? {
            warn!(preset = %cfg.preset, "embedding with a provider: symbol text leaves this machine, and so will queries");
            return Ok(rueca_embed::backend::load_named(&cache, &cfg.preset, &cfg.options())?);
        }
        let local = rueca_embed::backend::load(&cache, Self::preset(cfg)?, &cfg.options())?;
        Ok(match &cfg.endpoint {
            Some(e) => {
                info!(endpoint = %e.origin(), model = %e.model, "embedding documents through an endpoint");
                rueca_embed::backend::through_endpoint(local, e.clone())?
            }
            None => local,
        })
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
    /// first segment, then every vector), or 3 when
    /// [`EmbedConfig::switch_coverage`] below 1 published a partly covered
    /// one in between.
    pub publications: u32,
    /// Vectors the first of several publications carried: 0 when it was
    /// lexical; the cached ones of this model when the replaced snapshot
    /// served it (RFC 0007 §18.4); those of the model it served otherwise
    /// ([`VectorsReport::serving`], §18.5).
    #[serde(default)]
    pub kept: u64,
    /// The preset whose vectors the first publication carried while this
    /// one was embedded: a model switch. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<String>,
    /// The vectors are complete in the cache and not published
    /// ([`Flip::Hold`]): the snapshot still serves what it served.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held: bool,
    /// The store vector cache directory.
    pub cache_dir: String,
}

/// One symbol to embed.
struct Unit {
    node: u32,
    key: [u8; 32],
    text: String,
}

/// What the first publication of a pass carries (RFC 0007 §18.4, §18.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum First {
    /// Every vector of the target: the only publication.
    Complete,
    /// The target's cached vectors; the other symbols are listed missing.
    Target,
    /// The cached vectors of the model the replaced snapshot served.
    Serving,
    /// No vectors.
    Lexical,
}

/// The vectors of the model a snapshot served, for the symbols that
/// still exist.
struct ServingSet {
    meta: VectorsMeta,
    cache: VectorCache,
    /// `(node, vector key, cache location)`, by node.
    located: Vec<(u32, [u8; 32], (u8, u32))>,
    /// Nodes without a vector of that model, by node.
    missing: Vec<u32>,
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
    /// What the first publication carries.
    first: First,
    /// The model the replaced snapshot served, when it is another one.
    serving: Option<ServingSet>,
    /// Whether this pass may publish the target's vectors.
    target_allowed: bool,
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
        anyhow::ensure!(
            (0.0..=1.0).contains(&cfg.switch_coverage),
            "the switch coverage ({}) is outside 0..=1",
            cfg.switch_coverage
        );
        let mut units = build_units(graph, content, &meta.embed_key, meta.token_budget)?;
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
        let served = predecessor_vectors(store, entry_root);
        let same = served.as_ref().is_some_and(|m| m.embed_key == meta.embed_key.to_string());
        let serving = match served.filter(|_| !same) {
            Some(m) => match serving_set(&m, &units, meta.token_budget, graph, content, store) {
                Ok(s) => s,
                Err(e) => {
                    warn!(preset = %m.preset, "vectors: the vectors this snapshot served cannot be carried over: {e:#}");
                    None
                }
            },
            None => None,
        };
        let target_allowed = cfg.flip == Flip::Auto || same;
        let cached = units.len() - misses.len();
        let reached = units.is_empty() || cached as f64 / units.len() as f64 >= cfg.switch_coverage;
        let first = if misses.is_empty() && target_allowed {
            First::Complete
        } else if target_allowed && cached > 0 && (same || reached) {
            First::Target
        } else if serving.is_some() {
            First::Serving
        } else {
            First::Lexical
        };
        if let Some(s) = &serving {
            info!(
                serving = %s.meta.preset,
                target = %meta.preset,
                carried = s.located.len(),
                target_cached = cached,
                units = units.len(),
                "vectors: model switch"
            );
        }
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
            first,
            serving,
            target_allowed,
        })
    }

    /// What the first publication carries.
    pub(crate) fn first(&self) -> First {
        self.first
    }

    /// Whether the target's vectors stay unpublished ([`Flip::Hold`] on a
    /// snapshot that serves another model, or none).
    pub(crate) fn held(&self) -> bool {
        !self.target_allowed
    }

    /// How many of the misses to embed before a partly covered segment of
    /// the target is published: only when the first publication was not
    /// the target's, [`EmbedConfig::switch_coverage`] is below 1 and it is
    /// reached before the end. Rounded up to whole batches.
    fn early_publication(&self) -> Option<usize> {
        if !self.target_allowed || !matches!(self.first, First::Serving | First::Lexical) {
            return None;
        }
        let total = self.units.len();
        let cached = total - self.misses.len();
        let need = (self.cfg.switch_coverage * total as f64).ceil() as usize;
        let n = need.saturating_sub(cached).div_ceil(BATCH_UNITS) * BATCH_UNITS;
        (n < self.misses.len() && cached + n > 0).then_some(n)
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
    /// `at_threshold` is called once, between two batches, when
    /// [`EmbedConfig::switch_coverage`] is reached before the end: the
    /// caller publishes the partly covered segment ([`Pass::build`]).
    /// An error leaves the record `failed`, an interruption `interrupted`
    /// ([`Interrupted`]); either way the batches appended stay.
    pub(crate) fn embed_misses(
        &mut self,
        loader: &dyn EmbedderLoader,
        at_threshold: &mut dyn FnMut(&Pass) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if self.misses.is_empty() {
            return Ok(());
        }
        let started = Instant::now();
        let mut order = self.misses.clone();
        order.sort_by_key(|&i| self.units[i].key);
        let chars: Vec<u64> = order.iter().map(|&i| self.units[i].text.len() as u64).collect();
        let serving = self.serving.as_ref().filter(|_| self.first == First::Serving).map(|s| Serving {
            preset: s.meta.preset.clone(),
            embed_key: s.meta.embed_key.clone(),
            units: s.located.len() as u64,
        });
        let mut tracker = progress::Tracker::start(
            &self.store,
            progress::Start {
                root: &self.root,
                meta: &self.meta,
                model_key: &self.report.model_key,
                total: self.units.len() as u64,
                cached: self.report.cached,
                serving,
            },
            chars,
            self.cfg.hooks.progress.clone(),
        );
        let result = self.embed_in_parts(loader, &order, &mut tracker, at_threshold);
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

    /// The misses in one go, or in two with the early publication between
    /// them ([`Pass::early_publication`]); the model is loaded once.
    fn embed_in_parts(
        &mut self,
        loader: &dyn EmbedderLoader,
        order: &[usize],
        tracker: &mut progress::Tracker,
        at_threshold: &mut dyn FnMut(&Pass) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut embedder = None;
        let Some(n) = self.early_publication() else {
            return self.embed_batches(loader, order, order.len(), tracker, &mut embedder);
        };
        self.embed_batches(loader, &order[..n], order.len(), tracker, &mut embedder)?;
        self.index = self.cache.index()?;
        self.misses = order[n..].to_vec();
        self.misses.sort_unstable();
        self.first = First::Target;
        at_threshold(self)?;
        tracker.flipped();
        self.embed_batches(loader, &order[n..], order.len(), tracker, &mut embedder)
    }

    /// Embeds `part` of the pass's `total` misses, loading the model into
    /// `slot` on first use.
    fn embed_batches(
        &self,
        loader: &dyn EmbedderLoader,
        part: &[usize],
        total: usize,
        tracker: &mut progress::Tracker,
        slot: &mut Option<Box<dyn Embedder>>,
    ) -> anyhow::Result<()> {
        let interrupted = || self.cfg.hooks.interrupt.as_ref().is_some_and(|f| f.load(Ordering::SeqCst));
        let stop = |tracker: &progress::Tracker| Interrupted {
            embedded: tracker.embedded(),
            remaining: total as u64 - tracker.embedded(),
        };
        if interrupted() {
            return Err(stop(tracker).into());
        }
        let embedder = match slot {
            Some(e) => e,
            None => {
                match rueca_embed::budget::lower_priority(self.cfg.nice) {
                    Ok(Some(nice)) => info!(nice, "vectors: process priority lowered"),
                    Ok(None) => {}
                    Err(e) => warn!("vectors: cannot lower the process priority: {e}"),
                }
                let e = loader.load(&self.cfg)?;
                anyhow::ensure!(
                    e.meta().embed_key == self.meta.embed_key && e.dims() == self.cache.dims(),
                    "the loaded model does not match its record (embed key or width)"
                );
                slot.insert(e)
            }
        };
        for batch in part.chunks(BATCH_UNITS) {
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
                of = total,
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

    /// The vectors of the model the replaced snapshot served, read back
    /// from that model's cache directory: every symbol it has a vector
    /// for, the others listed as missing. The segment keeps that model's
    /// `vectors.meta`, so its queries load that model.
    pub(crate) fn build_serving(&self) -> anyhow::Result<VectorsWrite> {
        let s = self.serving.as_ref().context("no serving vectors to carry over")?;
        let mut out = VectorsWrite::new(s.meta.clone());
        for &node in &s.missing {
            out.push_missing(node)?;
        }
        for chunk in s.located.chunks(READ_ROWS) {
            let locs: Vec<(u8, u32)> = chunk.iter().map(|(_, _, l)| *l).collect();
            let rows = s.cache.read_located(&locs)?;
            for ((node, key, _), row) in chunk.iter().zip(&rows) {
                out.push(*node, *key, row)?;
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
    /// first of several carried. Every vector is in the cache: the entry's
    /// progress record, if it has one, says `done` (and keeps naming the
    /// model still served when the flip is held).
    pub(crate) fn finish(mut self, publications: u32, kept: u64) -> VectorsReport {
        self.report.publications = publications;
        self.report.kept = kept;
        self.report.held = self.held();
        self.report.serving = self.serving.as_ref().map(|s| s.meta.preset.clone());
        let held = self.held();
        progress::mark_done(&self.store, &self.root, self.units.len() as u64, self.report.embedded, held);
        self.report
    }
}

/// `vectors.meta` of the segment the catalog entry of `root` points at,
/// when it has vectors (any error reads as "none": the first publication
/// is lexical).
fn predecessor_vectors(store: &Path, root: &str) -> Option<VectorsMeta> {
    let st = rueca_segment::Store::open(store).ok()?;
    let entries = st.entries().ok()?;
    let seg = st.open_segment(&entries.iter().find(|e| e.root == root)?.segment_id).ok()?;
    seg.vectors_meta().filter(|m| m.rows > 0).cloned()
}

/// The vectors of the model `served` names for the units that still
/// exist, or `None` when they cannot be addressed: another canonical text
/// version, or a cache directory that is gone (`rueca vectors gc`, another
/// `RUECA_VECTOR_DIR`). The snapshot is then lexical until the flip.
fn serving_set(
    served: &VectorsMeta,
    units: &[Unit],
    target_budget: usize,
    graph: &ResolvedGraph,
    content: &(dyn Fn(&FileEntry) -> anyhow::Result<Vec<u8>> + Sync),
    store: &Path,
) -> anyhow::Result<Option<ServingSet>> {
    if served.text_builder_version != TEXT_BUILDER_VERSION {
        return Ok(None);
    }
    let Some(embed_key) = EmbedKey::from_hex(&served.embed_key) else { return Ok(None) };
    let Some(cache) = VectorCache::open(&vector_root(store), &served.embed_key)? else { return Ok(None) };
    // Same token budget, same canonical texts: only the keys differ.
    let mut keys: Vec<(u32, [u8; 32])> = if served.token_budget == target_budget {
        units.iter().map(|u| (u.node, *VectorKey::new(&embed_key, &u.text).as_bytes())).collect()
    } else {
        build_units(graph, content, &embed_key, served.token_budget)?.into_iter().map(|u| (u.node, u.key)).collect()
    };
    keys.sort_by_key(|k| k.0);
    let index = cache.index()?;
    let mut set = ServingSet { meta: served.clone(), cache, located: Vec::new(), missing: Vec::new() };
    for (node, key) in keys {
        match index.get(&key) {
            Some(loc) => set.located.push((node, key, loc)),
            None => set.missing.push(node),
        }
    }
    Ok((!set.located.is_empty()).then_some(set))
}

/// Every unit of the graph with its canonical text (cut for
/// `token_budget`) and its key under `embed_key`, file by file.
fn build_units(
    graph: &ResolvedGraph,
    content: &(dyn Fn(&FileEntry) -> anyhow::Result<Vec<u8>> + Sync),
    embed_key: &EmbedKey,
    token_budget: usize,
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
                    let text = canonical_text(node, &file.path, &bytes, &ms, token_budget);
                    let key = *VectorKey::new(embed_key, &text).as_bytes();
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
