//! Local indexing pipeline (RFC 0001 §7): walk a working tree, compute blob
//! SHAs, extract facts in parallel (cached by blob + extractor version),
//! resolve, and write a segment into the local store.
//!
//! Phases of [`index_worktree`]:
//!
//! 1. **Walk** the canonicalized root with the `ignore` crate: `.gitignore`,
//!    `.ignore`, `.git/info/exclude` and global git excludes are honored (also
//!    outside git repositories), plus a fixed list of dependency / build /
//!    cache directories, minified bundles, source maps and lockfiles (see
//!    [`EXCLUDED_DIRS`], [`is_excluded_file`]). Hidden files are *not*
//!    skipped (`.github/workflows/*.yml` matters); symlinks are not followed
//!    and not listed. Every remaining regular file is listed in the file table.
//! 2. **Read and extract** in parallel (`rayon`, `IndexOptions::threads`):
//!    each file is read once and its git blob SHA computed. Files larger than
//!    the budget (`skipped:size`) or binary (NUL in the first 8 KiB,
//!    `skipped:binary`) are listed but not extracted. Files with a language
//!    pack are extracted under `catch_unwind` (`skipped:panic`); extractor
//!    errors become `skipped:<reason>` (`size`, `timeout`, `parser`, `query`,
//!    `unsupported`, or the pack's own reason such as `data-shape`), parse
//!    errors `partial`. Files without a pack are `skipped:unsupported` (still
//!    listed and content-searchable) and have no language in the graph, even
//!    when `Language::from_path` recognizes them. Detection is by extension
//!    and file name (`Dockerfile`, `.env.*`); a C header (`.h`) is C++ when
//!    the snapshot has any C++ source or header; a file name without an
//!    extension whose `#!` line names a shell is shell
//!    (`Language::from_shebang`).
//! 3. **Facts cache**:
//!    `<store>/facts/<sha[0..2]>/<sha>-<lang>-v<version>-f<FACTS_FORMAT>.bin`
//!    holds `zstd(postcard(FileFacts))`, checked before extracting and written
//!    atomically (temp file + rename) after a successful extraction. The
//!    facts format ([`rueca_model::FACTS_FORMAT`]) is part of the key, so a
//!    change to the facts structs re-extracts once; entries of older formats
//!    are left in place and never read. Packs whose facts depend on the path
//!    (`LanguagePack::facts_depend_on_path`) add `-p<hash of the path>`.
//! 4. **Snapshot identity** from git, read with `gix` (see the `git` module):
//!    repository id from `remote.origin.url` (normalized by
//!    [`normalize_remote`]) else `local/<dirname>`; commit = `HEAD` id, else
//!    `"worktree"`; `branch` = the checked-out branch (none when detached);
//!    `dirty` = indexed content differs from the `HEAD` tree
//!    (computed from the blob SHAs of step 2, no `git` process).
//! 5. **Resolve** with `rueca_resolve::resolve`, **write** the segment with
//!    `rueca_segment::write_segment` (contents served from memory, or re-read
//!    from disk and verified against the blob SHA when more than 512 MiB of
//!    content was read), and **register** it in the store catalog under the
//!    canonical root.
//! 6. **Vectors** ([`IndexOptions::embed`], RFC 0007 §5.6, [`vectors`]):
//!    canonical texts and vector keys, a store vector cache lookup, then one
//!    publication with the `vectors.*` components when everything is cached,
//!    else the lexical segment first and, once the misses are embedded, a
//!    copy with vectors under a new id that replaces it in the catalog.
//!
//! Logging: one `info` summary per run and `debug` timings per phase
//! (`tracing`). [`IndexReport`] carries the same numbers.
//!
//! Organizations (RFC 0006 §7): [`org`] reads `rueca-org.toml`, indexes its
//! repositories with this pipeline and builds the organization layer, with
//! [`link`] computing package registries and cross-repository edges.
//!
//! Refs (RFC 0006 §9.3): [`refs`] resolves a branch, pull request, tag or
//! commit of a repository, exports its tree under `<store>/refs/` and indexes
//! that tree with this pipeline, the snapshot pinned to the ref
//! ([`IndexOptions::ref_name`], [`IndexOptions::commit`]).
//!
//! Service mode (RFC 0008 §7.6–§7.7): [`mirror`] keeps a bare, shallow,
//! blob-filtered mirror per repository; [`refs::export_with`] exports a
//! commit from it, listing the filtered-out blobs as [`AbsentFile`]s, and
//! [`index_worktree_with`] records them in the file table as `skipped:size`
//! gaps without content.

use std::collections::HashMap;
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use rayon::prelude::*;
use rueca_extract::{Budget, ExtractError, LanguagePack, ProjectFiles, Registry};
use rueca_model::{FileEntry, FileFacts, Language, SnapshotInfo, git_blob_sha};
use rueca_resolve::FileInput;
use rueca_segment::{ContentSource, SegmentMeta, Store};
use tracing::{debug, info, warn};

mod contract_link;
mod git;
#[cfg(test)]
mod golden;
pub mod link;
pub mod mirror;
pub mod org;
pub mod refs;
pub mod vectors;

pub use vectors::{
    EmbedConfig, EmbedHooks, EmbedderLoader, Flip, Interrupted, PresetLoader, ProgressSink, VectorsReport,
};

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct IndexOptions {
    /// Working-tree root to index.
    pub root: PathBuf,
    /// Store directory (see `rueca_segment::Store`).
    pub store: PathBuf,
    /// Repository id override; default `local/<dirname>` or derived from the
    /// git `origin` remote (`github.com/owner/name`).
    pub repo: Option<String>,
    #[serde(skip)]
    pub budget: Budget,
    /// Worker threads; `None` = available parallelism.
    pub threads: Option<usize>,
    /// Ref the tree at `root` is an export of (RFC 0006 §9.3; set by
    /// [`refs::index_ref`]). With [`IndexOptions::commit`] (and `repo`,
    /// both required with it) the snapshot is pinned instead of read from
    /// git: `branch` = this name, `commit` = that commit, `dirty` = false,
    /// and the catalog entry is marked as a ref snapshot
    /// (`CatalogEntry::ref_name`).
    #[serde(default)]
    pub ref_name: Option<String>,
    /// Full commit of the exported ref (see [`IndexOptions::ref_name`]).
    #[serde(default)]
    pub commit: Option<String>,
    /// Embed the snapshot's symbols (RFC 0007 §5.6, [`vectors`]); `None`
    /// indexes lexically only.
    #[serde(default)]
    pub embed: Option<EmbedConfig>,
}

impl IndexOptions {
    /// Refuses a run whose embedding would send code out of the process
    /// without `allow_remote` ([`EmbedConfig::remote_gate`]); a run that
    /// does not embed sends nothing.
    fn remote_gate(&self) -> rueca_embed::Result<()> {
        self.embed.as_ref().map_or(Ok(()), EmbedConfig::remote_gate)
    }

    /// The ref name and commit the snapshot is pinned to, when set. Both or
    /// neither must be set, and `repo` with them (an export has no `.git`
    /// to read an identity from).
    fn pinned(&self) -> anyhow::Result<Option<(&str, &str)>> {
        match (self.ref_name.as_deref(), self.commit.as_deref()) {
            (None, None) => Ok(None),
            (Some(r), Some(c)) => {
                anyhow::ensure!(self.repo.is_some(), "indexing ref `{r}` needs the repository id (`repo`)");
                Ok(Some((r, c)))
            }
            _ => anyhow::bail!("`ref_name` and `commit` are set together (a ref snapshot) or not at all"),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct IndexReport {
    pub segment: SegmentMeta,
    pub root: String,
    pub files_total: u64,
    pub files_extracted: u64,
    pub files_skipped: u64,
    pub facts_cache_hits: u64,
    pub references_total: u64,
    pub references_resolved: u64,
    pub duration_ms: u64,
    /// Extracted files with parse errors (included in `files_extracted`).
    pub files_partial: u64,
    /// Files without a language pack (docs, configs, other languages).
    pub files_unsupported: u64,
    /// Resolved references per strategy name.
    pub resolved_by_strategy: std::collections::BTreeMap<String, u64>,
    /// Unresolved references to builtins.
    pub references_builtin: u64,
    /// Unresolved references through names imported from non-project modules.
    pub references_external: u64,
    /// Wall-clock time per phase, in milliseconds.
    pub timings: PhaseTimings,
    /// The vectors pass, when the run embedded ([`IndexOptions::embed`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectors: Option<VectorsReport>,
}

/// Wall-clock milliseconds per indexing phase.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct PhaseTimings {
    pub walk_ms: u64,
    pub extract_ms: u64,
    pub resolve_ms: u64,
    pub write_ms: u64,
    /// The vectors pass: texts, cache lookup, embedding, second publication.
    #[serde(default)]
    pub embed_ms: u64,
}

/// Language packs shipped with this build (Python, TypeScript/TSX/JavaScript,
/// PHP, Java, C/C++, Markdown, Go, Rust, Protocol Buffers, shell, SQL, and the
/// structured data formats of `rueca-lang-data`).
pub fn default_registry() -> Registry {
    let mut r = Registry::new();
    r.register(Box::new(rueca_lang_python::PythonPack));
    r.register(Box::new(rueca_lang_typescript::TypeScriptPack));
    r.register(Box::new(rueca_lang_php::PhpPack::default()));
    r.register(Box::new(rueca_lang_java::JavaPack::default()));
    r.register(Box::new(rueca_lang_markdown::MarkdownPack));
    r.register(Box::new(rueca_lang_cpp::CppPack::default()));
    r.register(Box::new(rueca_lang_go::GoPack::default()));
    r.register(Box::new(rueca_lang_rust::RustPack::default()));
    r.register(Box::new(rueca_lang_proto::ProtoPack));
    r.register(Box::new(rueca_lang_shell::ShellPack));
    r.register(Box::new(rueca_lang_csharp::CSharpPack));
    r.register(Box::new(rueca_lang_kotlin::KotlinPack));
    r.register(Box::new(rueca_lang_ruby::RubyPack));
    r.register(Box::new(rueca_lang_sql::SqlPack));
    r.register(Box::new(rueca_lang_swift::SwiftPack));
    r.register(Box::new(rueca_lang_data::DataPack));
    r
}

/// Directory names never descended into.
pub const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "bower_components",
    "vendor",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    "coverage",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    "site-packages",
];

/// Lockfile names excluded from the file table.
pub const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lockb",
    "bun.lock",
    "poetry.lock",
    "Pipfile.lock",
    "pdm.lock",
    "uv.lock",
    "Cargo.lock",
    "composer.lock",
    "Gemfile.lock",
    "go.sum",
    // RFC 0003 §4.5: lockfiles of the structured-data ecosystems.
    ".terraform.lock.hcl",
    "packages.lock.json",
    "gradle.lockfile",
    "flake.lock",
    "Podfile.lock",
    "Package.resolved",
    "pubspec.lock",
    "mix.lock",
];

/// True for directory names excluded by the hard-coded list.
pub fn is_excluded_dir(name: &str) -> bool {
    EXCLUDED_DIRS.contains(&name)
}

/// True for file names excluded by the hard-coded list (minified bundles,
/// source maps, lockfiles).
pub fn is_excluded_file(name: &str) -> bool {
    // `.git` is a file in linked worktrees and submodules.
    name == ".git" || name.ends_with(".min.js") || name.ends_with(".map") || LOCKFILES.contains(&name)
}

/// Bytes inspected for NUL when detecting binary files.
const BINARY_SNIFF: usize = 8 * 1024;
/// Total file bytes kept in memory for the segment writer; beyond this the
/// writer's content source re-reads (and verifies) files from disk.
const CONTENT_MEMORY_CAP: u64 = 512 * 1024 * 1024;

/// A file of a ref export whose blob the repository does not have: a blob
/// a partial clone's filter left out (`--filter=blob:limit=<max_bytes + 1>`,
/// RFC 0008 §7.6), reported by [`refs::export_with`] instead of written.
/// [`index_worktree_with`] lists it in the file table as a coverage gap
/// (`skipped:size`) without content.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AbsentFile {
    /// Path relative to the export root (`/` separators).
    pub path: String,
    /// Git blob id (hex), from the tree.
    pub blob_sha: String,
    /// A lower bound of its size (the filter's limit): the real size is
    /// unknown without the blob.
    pub size: u64,
}

/// Indexes the working tree at `opts.root` (including uncommitted changes and
/// untracked, non-ignored files) and registers the new segment in the store.
/// With [`IndexOptions::embed`], embeds with the presets of `rueca-embed`.
pub fn index_worktree(opts: &IndexOptions) -> anyhow::Result<IndexReport> {
    index_worktree_with(opts, &[])
}

/// [`index_worktree`] of a ref export with `absent` files (see
/// [`AbsentFile`]): each is added to the file table as `skipped:size`
/// (counted in [`IndexReport::files_skipped`]) with its blob id and no
/// content, unless the walk found the path on disk.
pub fn index_worktree_with(opts: &IndexOptions, absent: &[AbsentFile]) -> anyhow::Result<IndexReport> {
    index_worktree_with_embedder(opts, absent, &PresetLoader { store: opts.store.clone() })
}

/// [`index_worktree_with`] with the embedder of the vectors pass
/// ([`IndexOptions::embed`]) supplied by `loader` instead of the presets of
/// `rueca-embed` (tests inject a weight-free embedder this way).
pub fn index_worktree_with_embedder(
    opts: &IndexOptions,
    absent: &[AbsentFile],
    loader: &dyn EmbedderLoader,
) -> anyhow::Result<IndexReport> {
    let started = Instant::now();
    // Before anything is read or published: code leaves the process only
    // with `allow_remote` (RFC 0007 §18.6).
    opts.remote_gate()?;
    let pinned = opts.pinned()?;
    let root = fs::canonicalize(&opts.root).with_context(|| format!("cannot access {}", opts.root.display()))?;
    anyhow::ensure!(root.is_dir(), "{} is not a directory", root.display());
    let root_str = root.to_string_lossy().into_owned();
    let mut timings = PhaseTimings::default();
    let store = Store::open(&opts.store).with_context(|| format!("cannot open store {}", opts.store.display()))?;

    // 1. Walk. A store inside the root (ref exports are source trees) is
    // never indexed; an export reads no ignore files above its own root.
    let t = Instant::now();
    let walk_opts = WalkOptions { skip: fs::canonicalize(&opts.store).ok(), parents: pinned.is_none() };
    let paths = walk(&root, &walk_opts)?;
    timings.walk_ms = t.elapsed().as_millis() as u64;
    debug!(files = paths.len(), ms = timings.walk_ms, "walk");

    let registry = default_registry();

    // 2–3. Read, hash, extract (cached).
    let t = Instant::now();
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads.unwrap_or(0))
        .thread_name(|i| format!("rueca-index-{i}"))
        .build()?;
    let facts_dir = opts.store.join("facts");
    let kept_bytes = AtomicU64::new(0);
    let ctx = ExtractCtx {
        root: &root,
        registry: &registry,
        budget: &opts.budget,
        facts_dir: &facts_dir,
        kept_bytes: &kept_bytes,
        cpp_headers: has_cpp(&paths),
    };
    let loaded: Vec<anyhow::Result<Loaded>> = pool.install(|| paths.par_iter().map(|p| ctx.load(p)).collect());
    let mut files = Vec::with_capacity(loaded.len());
    let mut contents: HashMap<String, Vec<u8>> = HashMap::new();
    let mut configs = std::collections::BTreeMap::new();
    let (mut extracted, mut skipped, mut partial, mut unsupported, mut hits) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for l in loaded {
        let l = match l {
            Ok(l) => l,
            Err(e) => {
                // Vanished or unreadable since the walk: leave it out.
                warn!("skipping unreadable file: {e:#}");
                continue;
            }
        };
        if l.cache_hit {
            hits += 1;
        }
        match l.input.status.as_str() {
            "ok" => extracted += 1,
            "partial" => {
                extracted += 1;
                partial += 1;
            }
            "skipped:unsupported" => unsupported += 1,
            _ => skipped += 1,
        }
        if let Some(text) = l.config {
            configs.insert(l.input.path.clone(), text);
        }
        if let Some(bytes) = l.bytes {
            contents.insert(l.input.path.clone(), bytes);
        }
        files.push(l.input);
    }
    let gaps = absent_inputs(absent, &paths, &registry);
    let absent_paths: std::collections::HashSet<String> = gaps.iter().map(|g| g.path.clone()).collect();
    skipped += gaps.len() as u64;
    files.extend(gaps);
    files.sort_by(|a, b| a.path.cmp(&b.path));
    // Only files that were read are part of the project (vanished ones are out).
    let project = ProjectFiles { paths: files.iter().map(|f| f.path.clone()).collect(), configs };
    timings.extract_ms = t.elapsed().as_millis() as u64;
    debug!(extracted, skipped, partial, unsupported, cache_hits = hits, ms = timings.extract_ms, "extract");

    // 4. Resolve.
    let t = Instant::now();
    let snapshot = match pinned {
        Some((ref_name, commit)) => pinned_snapshot(&root, opts.repo.as_deref().unwrap_or_default(), ref_name, commit),
        None => snapshot_info(&root, opts.repo.as_deref(), &files),
    };
    let files_total = files.len() as u64;
    let out = catch_unwind(AssertUnwindSafe(|| rueca_resolve::resolve(snapshot, files, &project, &registry)))
        .map_err(|_| anyhow::anyhow!("resolver panicked (a language pack's module hooks failed)"))?;
    if let Err(e) = out.graph.validate() {
        anyhow::bail!("resolver produced an invalid graph: {e}");
    }
    timings.resolve_ms = t.elapsed().as_millis() as u64;
    debug!(nodes = out.graph.nodes.len(), edges = out.graph.edges.len(), ms = timings.resolve_ms, "resolve");

    // 5. Write and register; with vectors, lexical first unless every
    // vector is cached (RFC 0007 §5.6).
    let t = Instant::now();
    let pass = prepare_vectors(&out.graph, &root, &contents, opts.embed.as_ref(), loader, &opts.store)?;
    let embed_prepare_ms = t.elapsed().as_millis() as u64;
    let source = WorktreeContent { root: &root, contents: std::sync::Mutex::new(contents), absent: absent_paths };
    let register = |meta: &SegmentMeta| -> anyhow::Result<()> {
        match pinned {
            Some((ref_name, _)) => store.register_ref(&root_str, meta, ref_name),
            None => store.register(&root_str, meta),
        }
        .context("registering segment")
    };
    let published = publish(&out.graph, &source, &store, pass, loader, &register)?;
    let (meta, vectors) = (published.meta, published.vectors);
    timings.write_ms = published.write_ms;
    timings.embed_ms = embed_prepare_ms + published.embed_ms;
    debug!(segment = %meta.id, bytes = meta.bytes, ms = timings.write_ms, embed_ms = timings.embed_ms, "write");

    let stats = out.stats;
    let report = IndexReport {
        segment: meta,
        root: root_str,
        files_total,
        files_extracted: extracted,
        files_skipped: skipped,
        facts_cache_hits: hits,
        references_total: stats.references_total,
        references_resolved: stats.references_resolved,
        duration_ms: started.elapsed().as_millis() as u64,
        files_partial: partial,
        files_unsupported: unsupported,
        resolved_by_strategy: stats.resolved_by_strategy,
        references_builtin: stats.references_builtin,
        references_external: stats.references_external,
        timings,
        vectors,
    };
    info!(
        root = %report.root,
        repo = %report.segment.snapshot.repo,
        files = report.files_total,
        extracted = report.files_extracted,
        skipped = report.files_skipped,
        cache_hits = report.facts_cache_hits,
        nodes = report.segment.node_count,
        edges = report.segment.edge_count,
        refs = report.references_total,
        resolved = report.references_resolved,
        ms = report.duration_ms,
        "indexed"
    );
    Ok(report)
}

/// The file-table rows of `absent` files the walk did not find on disk:
/// `skipped:size`, no facts, the language a pack would have extracted.
fn absent_inputs(absent: &[AbsentFile], walked: &[String], registry: &Registry) -> Vec<FileInput> {
    let cpp = has_cpp(walked);
    absent
        .iter()
        .filter(|a| walked.binary_search(&a.path).is_err())
        .map(|a| FileInput {
            path: a.path.clone(),
            blob_sha: a.blob_sha.clone(),
            language: Language::header_language(&a.path, cpp).filter(|l| registry.for_language(*l).is_some()),
            size: a.size,
            facts: None,
            status: "skipped:size".to_string(),
        })
        .collect()
}

/// The vectors pass up to the cache lookup, or `None` when the run stays
/// lexical (no [`IndexOptions::embed`], which also drops the entry's
/// progress record; or): an embedding that is not [`EmbedConfig::required`] and whose
/// preset, weights or cache are unusable warns instead of failing. Required
/// failures (every `rueca index --embed` / `RUECA_EMBED`) are errors before
/// anything is published.
fn prepare_vectors(
    graph: &rueca_model::ResolvedGraph,
    root: &Path,
    contents: &HashMap<String, Vec<u8>>,
    cfg: Option<&EmbedConfig>,
    loader: &dyn EmbedderLoader,
    store: &Path,
) -> anyhow::Result<Option<vectors::Pass>> {
    let root_str = root.to_string_lossy();
    let Some(cfg) = cfg else {
        // A lexical run: the entry is not being embedded any more.
        rueca_segment::progress::remove_progress(store, &root_str);
        return Ok(None);
    };
    let read = |f: &FileEntry| -> anyhow::Result<Vec<u8>> {
        if let Some(b) = contents.get(&f.path) {
            return Ok(b.clone());
        }
        let bytes = fs::read(root.join(&f.path))?;
        anyhow::ensure!(git_blob_sha(&bytes) == f.blob_sha, "{} changed while indexing", f.path);
        Ok(bytes)
    };
    let pass = vectors::Pass::prepare(graph, &read, cfg, loader, store, &root_str).and_then(|p| {
        if !p.all_cached() {
            loader.check(cfg)?;
        }
        Ok(p)
    });
    match pass {
        Ok(p) => Ok(Some(p)),
        Err(e) if cfg.required => Err(e.context(format!("vectors (preset `{}`)", cfg.preset))),
        Err(e) => {
            warn!("indexing lexically, vectors unavailable: {e:#}");
            Ok(None)
        }
    }
}

/// What [`publish`] published.
struct Published {
    meta: SegmentMeta,
    vectors: Option<VectorsReport>,
    write_ms: u64,
    embed_ms: u64,
}

/// Writes and registers the segment (RFC 0007 §18.4, §18.5): once with its
/// vectors when the pass found every vector cached; else a first segment,
/// then (after embedding the misses) a copy with every vector that replaces
/// it. The first segment ([`vectors::First`]) is lexical on a cold embed;
/// it carries the cached vectors when the snapshot it replaces served the
/// same model, and that other model's vectors when it served another one,
/// so queries stay hybrid. A switch coverage below 1 adds a publication in
/// between; a held flip ([`vectors::Flip::Hold`]) stops before the last.
fn publish(
    graph: &rueca_model::ResolvedGraph,
    source: &dyn ContentSource,
    store: &Store,
    pass: Option<vectors::Pass>,
    loader: &dyn EmbedderLoader,
    register: &dyn Fn(&SegmentMeta) -> anyhow::Result<()>,
) -> anyhow::Result<Published> {
    use vectors::First;
    let t = Instant::now();
    let write = |vw: Option<&rueca_segment::VectorsWrite>| -> anyhow::Result<SegmentMeta> {
        let meta = rueca_segment::write_segment_with(graph, source, &store.dir, vw).context("writing segment")?;
        register(&meta)?;
        Ok(meta)
    };
    let Some(mut p) = pass else {
        let meta = write(None)?;
        return Ok(Published { meta, vectors: None, write_ms: t.elapsed().as_millis() as u64, embed_ms: 0 });
    };
    let carried = match p.first() {
        First::Complete => Some(p.build(false)?),
        First::Target => Some(p.build(true)?),
        First::Serving => Some(p.build_serving()?),
        First::Lexical => None,
    };
    let first = write(carried.as_ref())?;
    let write_ms = t.elapsed().as_millis() as u64;
    if p.first() == First::Complete {
        return Ok(Published { meta: first, vectors: Some(p.finish(1, 0)), write_ms, embed_ms: 0 });
    }
    let kept = carried.map_or(0, |k| k.len() as u64);
    let what = match p.first() {
        First::Serving => "the segment with the previous model's vectors is published",
        First::Target => "the segment with the vectors that existed is published",
        _ => "the lexical segment is published",
    };
    let t = Instant::now();
    let required = p.required();
    // The registered segment, replaced by each publication that follows.
    let current = std::cell::RefCell::new(first);
    let publications = std::cell::Cell::new(1_u32);
    let republish = |p: &vectors::Pass, partial: bool| -> anyhow::Result<()> {
        let vw = p.build(partial)?;
        let seg = store.open_segment(&current.borrow().id)?;
        let meta = store.republish_with_vectors(&seg, &vw)?;
        register(&meta)?;
        current.replace(meta);
        publications.set(publications.get() + 1);
        Ok(())
    };
    let embedded = p.embed_misses(loader, &mut |p| republish(p, true));
    let done = embedded.and_then(|()| if p.held() { Ok(()) } else { republish(&p, false) });
    let meta = current.into_inner();
    match done {
        Ok(()) => {
            let embed_ms = t.elapsed().as_millis() as u64;
            Ok(Published { meta, vectors: Some(p.finish(publications.get(), kept)), write_ms, embed_ms })
        }
        Err(e) if e.downcast_ref::<vectors::Interrupted>().is_some() => Err(e.context(what)),
        Err(e) => {
            p.mark_failed(&e);
            if required {
                return Err(e.context(format!("embedding ({what})")));
            }
            warn!("vectors not published ({what}): {e:#}");
            Ok(Published { meta, vectors: None, write_ms, embed_ms: t.elapsed().as_millis() as u64 })
        }
    }
}

// ---------------------------------------------------------------------------
// Walk
// ---------------------------------------------------------------------------

/// What [`walk`] adds to the fixed rules.
#[derive(Debug, Default)]
struct WalkOptions {
    /// A directory never entered (the store, when it lies inside the root).
    skip: Option<PathBuf>,
    /// Read ignore files of the root's parent directories (working trees:
    /// yes; ref exports under the store: no, their parents are not theirs).
    parents: bool,
}

/// Repository-relative paths (`/` separators) of every indexable regular file
/// under `root`, sorted.
fn walk(root: &Path, opts: &WalkOptions) -> anyhow::Result<Vec<String>> {
    let mut builder = ignore::WalkBuilder::new(root);
    let skip = opts.skip.clone();
    builder
        // Hidden files are listed (`.github/workflows`, `.eslintrc.js`): only
        // ignore rules and the hard excludes decide.
        .hidden(false)
        .ignore(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(opts.parents)
        .require_git(false)
        .follow_links(false)
        .filter_entry(move |e| keep_entry(e) && skip.as_deref().is_none_or(|s| e.depth() == 0 || e.path() != s));
    let mut out = Vec::new();
    for entry in builder.build() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warn!("walk: {e}");
                continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(root) else { continue };
        match slash_path(rel) {
            Some(p) => out.push(p),
            None => warn!("walk: skipping non-UTF-8 path {}", entry.path().display()),
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Whether the walk enters a directory (the root always) or lists a file.
fn keep_entry(e: &ignore::DirEntry) -> bool {
    let name = e.file_name().to_string_lossy();
    if e.file_type().is_some_and(|t| t.is_dir()) {
        e.depth() == 0 || !is_excluded_dir(&name)
    } else {
        !is_excluded_file(&name)
    }
}

/// A relative path with `/` separators; `None` when a component is not
/// UTF-8 or the path is empty.
fn slash_path(rel: &Path) -> Option<String> {
    let parts: Vec<&str> = rel.components().map(|c| c.as_os_str().to_str()).collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

// ---------------------------------------------------------------------------
// Read + extract
// ---------------------------------------------------------------------------

struct ExtractCtx<'a> {
    root: &'a Path,
    registry: &'a Registry,
    budget: &'a Budget,
    facts_dir: &'a Path,
    kept_bytes: &'a AtomicU64,
    /// The snapshot has C++ sources: `.h` headers are C++ (RFC 0003 §9.2).
    cpp_headers: bool,
}

/// The language of a file: by path (a `.h` header is C++ when the
/// snapshot has C++), else, for a name without an extension, by its `#!`
/// line (shell scripts such as `bin/tool`; RFC 0003 §10.4c).
fn detect_language(rel: &str, cpp_headers: bool, bytes: &[u8]) -> Option<Language> {
    Language::header_language(rel, cpp_headers).or_else(|| {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let extensionless = !name.trim_start_matches('.').contains('.');
        if extensionless { Language::from_shebang(&bytes[..bytes.len().min(256)]) } else { None }
    })
}

/// Whether any path is a C++ source or header (decides `.h`).
fn has_cpp(paths: &[String]) -> bool {
    paths.iter().any(|p| Language::from_path(p) == Some(Language::Cpp))
}

struct Loaded {
    input: FileInput,
    /// Content kept for the segment writer (`None` = re-read from disk).
    bytes: Option<Vec<u8>>,
    /// Text of a module-resolution config file (`ProjectFiles::is_config_file`).
    config: Option<String>,
    cache_hit: bool,
}

impl ExtractCtx<'_> {
    fn load(&self, rel: &str) -> anyhow::Result<Loaded> {
        let abs = self.root.join(rel);
        let bytes = fs::read(&abs).with_context(|| format!("reading {}", abs.display()))?;
        let blob_sha = git_blob_sha(&bytes);
        let size = bytes.len() as u64;
        let detected = detect_language(rel, self.cpp_headers, &bytes);
        let pack = detected.and_then(|l| self.registry.for_language(l).map(|p| (l, p)));
        // A language without a registered pack is not recorded (status `text`).
        let language = pack.map(|(l, _)| l);
        let mut cache_hit = false;
        let (facts, status) = if bytes.len() > self.budget.max_bytes {
            (None, "skipped:size".to_string())
        } else if bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0) {
            (None, "skipped:binary".to_string())
        } else if let Some((lang, pack)) = pack {
            let path_key = pack.facts_depend_on_path().then_some(rel);
            let cache = self.cache_path(&blob_sha, lang, pack.extractor_version(), path_key);
            match read_cached(&cache) {
                Some(f) => {
                    cache_hit = true;
                    let status = status_of(&f);
                    (Some(f), status)
                }
                None => match self.extract(pack, rel, lang, &bytes) {
                    Ok(f) => {
                        if let Err(e) = write_cached(&cache, &f) {
                            debug!("facts cache write failed for {rel}: {e:#}");
                        }
                        let status = status_of(&f);
                        (Some(f), status)
                    }
                    Err(reason) => (None, format!("skipped:{reason}")),
                },
            }
        } else {
            (None, "skipped:unsupported".to_string())
        };
        let keep = bytes.len() <= self.budget.max_bytes
            && self.kept_bytes.fetch_add(size, Ordering::Relaxed) + size <= CONTENT_MEMORY_CAP;
        let config = (ProjectFiles::is_config_file(rel) && size <= ProjectFiles::max_config_bytes(rel))
            .then(|| String::from_utf8(bytes.clone()).ok())
            .flatten();
        let input = FileInput { path: rel.to_string(), blob_sha, language, size, facts, status };
        Ok(Loaded { input, bytes: keep.then_some(bytes), config, cache_hit })
    }

    fn extract(&self, pack: &dyn LanguagePack, rel: &str, lang: Language, bytes: &[u8]) -> Result<FileFacts, String> {
        match catch_unwind(AssertUnwindSafe(|| pack.extract(rel, lang, bytes, self.budget))) {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(e)) => {
                debug!("extract {rel}: {e}");
                Err(match e {
                    ExtractError::TooLarge { .. } => "size".into(),
                    ExtractError::Timeout => "timeout".into(),
                    ExtractError::Parser(_) => "parser".into(),
                    ExtractError::Unsupported(_) => "unsupported".into(),
                    ExtractError::Query(_) => "query".into(),
                    ExtractError::Skipped(reason) => reason,
                })
            }
            Err(_) => {
                warn!("extractor panicked on {rel}");
                Err("panic".into())
            }
        }
    }

    /// `<sha>-<lang>-v<version>-f<FACTS_FORMAT>[-p<path hash>].bin`; the
    /// path hash only for packs whose facts depend on the path.
    fn cache_path(&self, sha: &str, lang: Language, version: u32, path: Option<&str>) -> PathBuf {
        link::facts_cache_path(self.facts_dir, sha, lang, version, path)
    }
}

fn status_of(f: &FileFacts) -> String {
    if f.parse_errors > 0 { "partial".into() } else { "ok".into() }
}

fn read_cached(path: &Path) -> Option<FileFacts> {
    let compressed = fs::read(path).ok()?;
    let raw = zstd::decode_all(compressed.as_slice()).ok()?;
    postcard::from_bytes(&raw).ok()
}

fn write_cached(path: &Path, facts: &FileFacts) -> anyhow::Result<()> {
    let dir = path.parent().context("cache path has no parent")?;
    fs::create_dir_all(dir)?;
    let raw = postcard::to_stdvec(facts)?;
    let compressed = zstd::encode_all(raw.as_slice(), 3)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, &compressed)?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Content source
// ---------------------------------------------------------------------------

/// Serves file bytes read during extraction; each buffer is handed over (not
/// copied) on first request. Files not kept in memory are re-read and
/// verified against their blob SHA.
struct WorktreeContent<'a> {
    root: &'a Path,
    contents: std::sync::Mutex<HashMap<String, Vec<u8>>>,
    /// Paths of [`AbsentFile`]s: no content anywhere.
    absent: std::collections::HashSet<String>,
}

impl ContentSource for WorktreeContent<'_> {
    fn absent(&self, file: &FileEntry) -> bool {
        self.absent.contains(&file.path)
    }

    fn content(&self, file: &FileEntry) -> std::io::Result<Vec<u8>> {
        let kept = self.contents.lock().unwrap_or_else(|p| p.into_inner()).remove(&file.path);
        if let Some(c) = kept {
            return Ok(c);
        }
        let bytes = fs::read(self.root.join(&file.path))?;
        if git_blob_sha(&bytes) != file.blob_sha {
            return Err(std::io::Error::other(format!("{} changed while indexing", file.path)));
        }
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// Snapshot info
// ---------------------------------------------------------------------------

/// The repository id of the working tree at `root` (any path to it; it is
/// canonicalized), as
/// [`index_worktree`] records it: `repo_override`, else the normalized
/// `remote.origin.url` of the enclosing git repository, else
/// `local/<dirname>`.
pub fn repo_id(root: &Path, repo_override: Option<&str>) -> String {
    // Canonical, like `index_worktree`'s root: a path through a symbolic
    // link derives the same id as its target.
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    repo_override.map(str::to_string).or_else(|| git::origin_repo_id(&root)).unwrap_or_else(|| local_repo_id(&root))
}

/// `local/<dirname>` of a root outside a hosted repository.
fn local_repo_id(root: &Path) -> String {
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    format!("local/{name}")
}

/// Snapshot identity from git (via `gix`, see [`git`]): repo id from
/// `remote.origin.url` (else `local/<dirname>`), commit = `HEAD` (else
/// `"worktree"`), dirty = indexed content differs from `HEAD`.
fn snapshot_info(root: &Path, repo_override: Option<&str>, files: &[FileInput]) -> SnapshotInfo {
    let info = git::read(root);
    let repo = repo_override
        .map(str::to_string)
        .or_else(|| info.as_ref().and_then(|i| i.repo_id.clone()))
        .unwrap_or_else(|| local_repo_id(root));
    let commit = info.as_ref().and_then(|i| i.commit.clone()).unwrap_or_else(|| "worktree".into());
    let dirty = match &info {
        Some(i) => git::is_dirty(i, root, files.iter().map(|f| (f.path.as_str(), f.blob_sha.as_str()))),
        None => true,
    };
    SnapshotInfo {
        repo,
        commit,
        dirty,
        branch: info.as_ref().and_then(|i| i.branch.clone()),
        root: Some(root.to_string_lossy().into_owned()),
        indexed_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        rueca_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// The identity of a ref export (RFC 0006 §9.3): what the caller pinned, no
/// git read (the export has no `.git`); never dirty.
fn pinned_snapshot(root: &Path, repo: &str, ref_name: &str, commit: &str) -> SnapshotInfo {
    SnapshotInfo {
        repo: repo.to_string(),
        commit: commit.to_string(),
        dirty: false,
        branch: Some(ref_name.to_string()),
        root: Some(root.to_string_lossy().into_owned()),
        indexed_at: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        rueca_version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// Normalizes a git remote URL to `host/owner/name`:
/// `git@github.com:o/r.git`, `https://user@github.com/o/r(.git)`,
/// `ssh://git@host:22/o/r` → `github.com/o/r` / `host/o/r`.
pub fn normalize_remote(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let host = host.split(':').next()?;
        (host, path)
    } else if let Some((user_host, path)) = url.split_once(':') {
        // scp-like `git@host:owner/name`.
        if user_host.contains('/') {
            return None;
        }
        (user_host.rsplit('@').next()?, path)
    } else {
        return None;
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some(format!("{}/{}", host.to_ascii_lowercase(), path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rueca_model::FACTS_FORMAT;

    #[test]
    fn remote_normalization() {
        assert_eq!(normalize_remote("git@github.com:o/r.git").as_deref(), Some("github.com/o/r"));
        assert_eq!(normalize_remote("https://github.com/o/r").as_deref(), Some("github.com/o/r"));
        assert_eq!(normalize_remote("https://github.com/o/r.git").as_deref(), Some("github.com/o/r"));
        assert_eq!(normalize_remote("https://user:tok@GitHub.com/o/r.git/").as_deref(), Some("github.com/o/r"));
        assert_eq!(
            normalize_remote("ssh://git@gitlab.example.com:2222/g/sub/r.git").as_deref(),
            Some("gitlab.example.com/g/sub/r")
        );
        assert_eq!(normalize_remote("/local/path/repo"), None);
        assert_eq!(normalize_remote(""), None);
    }

    #[test]
    fn exclusions() {
        assert!(is_excluded_dir("node_modules"));
        assert!(is_excluded_dir("__pycache__"));
        assert!(!is_excluded_dir("src"));
        assert!(is_excluded_file("app.min.js"));
        assert!(is_excluded_file("app.js.map"));
        assert!(is_excluded_file("package-lock.json"));
        assert!(!is_excluded_file("package.json"));
    }

    #[test]
    fn walk_respects_ignores_and_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |p: &str, c: &[u8]| {
            let path = root.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, c).unwrap();
        };
        write(".gitignore", b"generated/\n*.log\n");
        write("src/a.py", b"x = 1\n");
        write("generated/b.py", b"y = 2\n");
        write("debug.log", b"log\n");
        write("node_modules/m/index.js", b"//\n");
        write("web/app.min.js", b"//\n");
        write("yarn.lock", b"\n");
        write(".github/ci.yml", b"on: push\n");
        write(".git/config", b"\n");
        write("sub/.git", b"gitdir: ../x\n");
        write("venv/lib/x.py", b"\n");
        write("pkg/__pycache__/a.pyc", b"\x00");
        write("README.md", b"# hi\n");
        let paths = walk(root, &WalkOptions { parents: true, ..Default::default() }).unwrap();
        let expected = [".github/ci.yml", ".gitignore", "README.md", "src/a.py"];
        assert_eq!(paths, expected.map(String::from).to_vec());
    }

    /// A C/C++-like pack that skips files named `skip*` with its own reason.
    struct FakeC;

    impl LanguagePack for FakeC {
        fn languages(&self) -> &'static [Language] {
            &[Language::C, Language::Cpp]
        }
        fn extractor_version(&self) -> u32 {
            3
        }
        fn extract(&self, path: &str, _: Language, _: &[u8], _: &Budget) -> Result<FileFacts, ExtractError> {
            if path.contains("skip") {
                return Err(ExtractError::Skipped("data-shape".into()));
            }
            Ok(FileFacts { line_count: 1, ..Default::default() })
        }
        fn module_name(&self, _: &str, _: &ProjectFiles) -> String {
            String::new()
        }
        fn resolve_import(&self, _: &str, _: &rueca_model::Import, _: &ProjectFiles) -> Option<String> {
            None
        }
        fn is_builtin(&self, _: &str) -> bool {
            false
        }
        fn self_receivers(&self) -> &'static [&'static str] {
            &[]
        }
        fn facts_depend_on_path(&self) -> bool {
            true
        }
    }

    fn load_all(root: &Path, registry: &Registry, store: &Path) -> Vec<Loaded> {
        let paths = walk(root, &WalkOptions { parents: true, ..Default::default() }).unwrap();
        let kept = AtomicU64::new(0);
        let budget = Budget::default();
        let facts_dir = store.join("facts");
        let ctx = ExtractCtx {
            root,
            registry,
            budget: &budget,
            facts_dir: &facts_dir,
            kept_bytes: &kept,
            cpp_headers: has_cpp(&paths),
        };
        paths.iter().map(|p| ctx.load(p).unwrap()).collect()
    }

    #[test]
    fn languages_headers_skips_and_cache_key() {
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let write = |p: &str| {
            let path = dir.path().join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x\n").unwrap();
        };
        for p in ["c/a.c", "c/a.h", "cpp/b.cc", "cpp/b.h", "cpp/skip.cc", "go/main.go", "config.yaml"] {
            write(p);
        }
        let mut registry = Registry::new();
        registry.register(Box::new(FakeC));
        // Two roots: one C-only, one with C++ sources.
        let c_only = load_all(&dir.path().join("c"), &registry, store.path());
        let lang = |v: &[Loaded], p: &str| v.iter().find(|l| l.input.path == p).unwrap().input.language;
        assert_eq!(lang(&c_only, "a.h"), Some(Language::C));
        let mixed = load_all(dir.path(), &registry, store.path());
        assert_eq!(lang(&mixed, "cpp/b.h"), Some(Language::Cpp), "`.h` is C++ when the snapshot has C++");
        assert_eq!(lang(&mixed, "c/a.h"), Some(Language::Cpp));
        // Detected but no pack registered: no language, status unsupported.
        let go = mixed.iter().find(|l| l.input.path == "go/main.go").unwrap();
        assert_eq!((go.input.language, go.input.status.as_str()), (None, "skipped:unsupported"));
        assert_eq!(lang(&mixed, "config.yaml"), None);
        // A pack's own skip reason.
        let skipped = mixed.iter().find(|l| l.input.path == "cpp/skip.cc").unwrap();
        assert_eq!(skipped.input.status, "skipped:data-shape");
        assert!(skipped.input.facts.is_none());
        // The facts cache key carries the facts format: entries written by
        // an older format are never read.
        let sha = git_blob_sha(b"x\n");
        let path_hash = &git_blob_sha(b"cpp/b.cc")[..16];
        let key =
            store.path().join("facts").join(&sha[..2]).join(format!("{sha}-cpp-v3-f{FACTS_FORMAT}-p{path_hash}.bin"));
        assert!(key.exists(), "{}", key.display());
        let old = store.path().join("facts").join(&sha[..2]).join(format!("{sha}-c-v3.bin"));
        fs::write(&old, b"not postcard").unwrap();
        let again = load_all(&dir.path().join("c"), &registry, store.path());
        assert!(again.iter().filter(|l| l.input.facts.is_some()).all(|l| l.cache_hit));
    }

    #[test]
    fn facts_cache_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ab").join("x.bin");
        let facts = FileFacts { parse_errors: 2, line_count: 7, ..Default::default() };
        write_cached(&path, &facts).unwrap();
        assert_eq!(read_cached(&path), Some(facts));
        assert_eq!(read_cached(&dir.path().join("missing.bin")), None);
    }
}
