//! `rueca vectors gc`: deletes the vector cache directories nothing uses
//! (RFC 0007 §18.5, rule 6).
//!
//! The store vector cache has one directory per embed key
//! (`rueca_segment::vcache`). After a model switch the old model's
//! directory is no longer needed, and it can be large: 100,000 symbols of a
//! 1,024-dimension model are about 200 MB.
//!
//! A directory is **referenced**, and kept, when
//!
//! - a segment in the store has vectors of that embed key (every segment
//!   file is read, registered or not: an organization generation may still
//!   pin one the catalog has replaced), or
//! - a progress record names it: the model being embedded, which no
//!   segment has yet during a switch, or the one still served.
//!
//! An unreferenced directory is deleted once nothing was written to it for
//! the **grace** period (24 h by default), so a switch back within a day
//! costs nothing. `--grace 0` deletes at once.
//!
//! A directory under `RUECA_VECTOR_DIR` may serve stores this command
//! cannot see. There, nothing is deleted unless it is **named**
//! ([`GcOptions::keys`]), and a named directory this store references is
//! still kept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use rueca_segment::Store;
use rueca_segment::progress::progress_dir;
use rueca_segment::vcache::{VECTOR_DIR_ENV, vector_root};
use serde::Serialize;

/// Default grace: what service mode's sweep uses (RFC 0008 §5.8).
pub const DEFAULT_GRACE: Duration = Duration::from_secs(24 * 3600);

/// How `rueca vectors gc` runs.
#[derive(Debug, Clone)]
pub struct GcOptions {
    /// An unreferenced directory is deleted only when nothing was written
    /// to it for this long.
    pub grace: Duration,
    /// Report what would be deleted and delete nothing.
    pub dry_run: bool,
    /// Embed keys (or unambiguous prefixes) to delete; the only way to
    /// delete from a shared `RUECA_VECTOR_DIR`. Empty: every unreferenced
    /// directory of a store-local cache.
    pub keys: Vec<String>,
}

impl Default for GcOptions {
    fn default() -> Self {
        GcOptions { grace: DEFAULT_GRACE, dry_run: false, keys: Vec::new() }
    }
}

/// What happened to one cache directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GcAction {
    /// Deleted (or, in a dry run, would be).
    Removed,
    /// A segment or a progress record uses it.
    Referenced,
    /// Unreferenced, written to within the grace period.
    WithinGrace,
    /// Unreferenced, in a shared directory, and not named.
    NotNamed,
    /// Unreferenced, and other directories were named instead.
    NotSelected,
}

/// One cache directory.
#[derive(Debug, Clone, Serialize)]
pub struct GcDir {
    /// The directory's name: an embed key.
    pub embed_key: String,
    /// The preset a segment or a progress record names for it, when one
    /// does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// Bytes on disk.
    pub bytes: u64,
    /// Seconds since anything in it was written.
    pub idle_s: u64,
    /// What was done.
    pub action: GcAction,
}

/// What `rueca vectors gc` did.
#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    /// The vector cache.
    pub root: PathBuf,
    /// It is `RUECA_VECTOR_DIR`: possibly shared with other stores.
    pub shared: bool,
    /// Nothing was deleted.
    pub dry_run: bool,
    /// Every directory, by embed key.
    pub dirs: Vec<GcDir>,
    /// Bytes deleted (or that a dry run would delete).
    pub freed_bytes: u64,
}

/// Embed keys in use, with the preset that names each.
fn referenced(store: &Path) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let st = Store::open(store)?;
    let segments = store.join("segments");
    let listing = match std::fs::read_dir(&segments) {
        Ok(l) => Some(l),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", segments.display())),
    };
    for file in listing.into_iter().flatten() {
        let path = file?.path();
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if path.extension().and_then(|e| e.to_str()) != Some("rcseg") {
            continue;
        }
        // A segment that cannot be read might use anything: refuse to
        // guess rather than delete what it needs.
        let seg = st.open_segment(id).with_context(|| format!("reading segment {id} to see which vectors it uses"))?;
        if let Some(m) = seg.vectors_meta() {
            out.insert(m.embed_key.clone(), m.preset.clone());
        }
    }
    let records = match std::fs::read_dir(progress_dir(store)) {
        Ok(l) => Some(l),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("reading the progress records"),
    };
    for file in records.into_iter().flatten() {
        let path = file?.path();
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Ok(p) = serde_json::from_str::<rueca_segment::progress::EmbedProgress>(&text) else { continue };
        if !p.embed_key.is_empty() {
            out.entry(p.embed_key).or_insert(p.preset);
        }
        if let Some(s) = p.serving {
            out.entry(s.embed_key).or_insert(s.preset);
        }
    }
    Ok(out)
}

/// Bytes of a directory's files and the latest modification among them.
fn measure(dir: &Path) -> std::io::Result<(u64, SystemTime)> {
    let mut bytes = 0;
    let mut latest = std::fs::metadata(dir)?.modified()?;
    for f in std::fs::read_dir(dir)? {
        let meta = f?.metadata()?;
        bytes += meta.len();
        latest = latest.max(meta.modified()?);
    }
    Ok((bytes, latest))
}

/// The cache directories under `root`, by name: only what the cache
/// itself creates, directories named by a hexadecimal embed key.
fn cache_dirs(root: &Path) -> anyhow::Result<Vec<String>> {
    let listing = match std::fs::read_dir(root) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
    };
    let mut names = Vec::new();
    for d in listing {
        let d = d?;
        let name = d.file_name().to_string_lossy().into_owned();
        if d.file_type()?.is_dir() && !name.is_empty() && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// The directories `keys` name: each key is an embed key or the start of
/// exactly one.
fn named<'a>(keys: &[String], names: &'a [String], root: &Path) -> anyhow::Result<Vec<&'a str>> {
    let mut out = Vec::new();
    for key in keys {
        let hits: Vec<&String> = names.iter().filter(|n| n.starts_with(key.as_str())).collect();
        match hits.as_slice() {
            [one] => out.push(one.as_str()),
            [] => anyhow::bail!("no vector cache directory starts with `{key}` in {}", root.display()),
            many => anyhow::bail!("`{key}` matches {} vector cache directories; give more of the key", many.len()),
        }
    }
    Ok(out)
}

/// What to do with one directory.
fn decide(name: &str, in_use: bool, named: &[&str], shared: bool, idle: Duration, grace: Duration) -> GcAction {
    if in_use {
        GcAction::Referenced
    } else if !named.is_empty() && !named.contains(&name) {
        GcAction::NotSelected
    } else if shared && named.is_empty() {
        GcAction::NotNamed
    } else if idle < grace {
        GcAction::WithinGrace
    } else {
        GcAction::Removed
    }
}

/// Deletes the vector cache directories of `store` that nothing uses.
///
/// # Errors
///
/// A segment or the cache cannot be read (nothing is deleted then), a
/// named key that matches no directory or several, or a deletion fails.
pub fn gc(store: &Path, opts: &GcOptions) -> anyhow::Result<GcReport> {
    let root = vector_root(store);
    let shared = std::env::var_os(VECTOR_DIR_ENV).is_some_and(|d| !d.is_empty());
    let mut report = GcReport { root: root.clone(), shared, dry_run: opts.dry_run, dirs: Vec::new(), freed_bytes: 0 };
    let names = cache_dirs(&root)?;
    if names.is_empty() && opts.keys.is_empty() {
        return Ok(report);
    }
    let named = named(&opts.keys, &names, &root)?;
    let in_use = referenced(store)?;
    let now = SystemTime::now();
    for name in &names {
        let dir = root.join(name);
        let (bytes, latest) = measure(&dir).with_context(|| format!("reading {}", dir.display()))?;
        let idle = now.duration_since(latest).unwrap_or_default();
        let action = decide(name, in_use.contains_key(name), &named, shared, idle, opts.grace);
        if action == GcAction::Removed {
            if !opts.dry_run {
                std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
            }
            report.freed_bytes += bytes;
        }
        report.dirs.push(GcDir {
            embed_key: name.clone(),
            preset: in_use.get(name).cloned(),
            bytes,
            idle_s: idle.as_secs(),
            action,
        });
    }
    Ok(report)
}
