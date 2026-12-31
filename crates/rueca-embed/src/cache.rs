//! The weights cache (RFC 0007 §4.4).
//!
//! ```text
//! <models>/<preset>/<file>          the GGUF file, as published
//! <models>/<preset>/<file>.sha256   its verified sha256 (written after the check)
//! <models>/<preset>/.<file>.part-*  a download in progress
//! ```
//!
//! A custom entry (`custom:<name>`, [`crate::registry`]) with a `url`
//! lives under `<models>/custom-<name>/`. One with a local `path` is used
//! where it is and never enters the cache.
//!
//! `<models>` is `$RUECA_MODEL_DIR` when set (shared by several stores and
//! by the bench), else `<store>/models`. A file is hashed once, after
//! download or the first time a hand-placed file is used; afterwards its
//! sidecar and size stand for it.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};
use crate::presets::{Preset, WeightsFile};

/// Environment variable that moves the cache out of the store.
pub const MODEL_DIR_ENV: &str = "RUECA_MODEL_DIR";

/// Progress callback of a download: bytes written so far, total bytes.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

/// State of one preset in the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    /// No file.
    Missing,
    /// The file is there but not verified yet (no sidecar, or a size
    /// mismatch that the next use reports).
    Unverified,
    /// The file matches the manifest.
    Verified,
}

/// A weights cache rooted at one directory.
#[derive(Debug, Clone)]
pub struct ModelCache {
    root: PathBuf,
}

impl ModelCache {
    /// A cache rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The cache of a store: `$RUECA_MODEL_DIR`, else `<store>/models`.
    #[must_use]
    pub fn for_store(store: &Path) -> Self {
        match std::env::var_os(MODEL_DIR_ENV) {
            Some(dir) if !dir.is_empty() => Self::new(dir),
            _ => Self::new(store.join("models")),
        }
    }

    /// The cache root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `<models>/<preset>/`.
    #[must_use]
    pub fn preset_dir(&self, preset: &Preset) -> PathBuf {
        self.root.join(crate::registry::cache_dir_name(preset))
    }

    /// Where the preset's weights file lives (or would live).
    #[must_use]
    pub fn weights_path(&self, preset: &Preset) -> PathBuf {
        match preset.weights.local {
            Some(path) => PathBuf::from(path),
            None => self.preset_dir(preset).join(preset.weights.file_name),
        }
    }

    /// The preset's state in the cache.
    #[must_use]
    pub fn state(&self, preset: &Preset) -> CacheState {
        let w = &preset.weights;
        let path = self.weights_path(preset);
        match fs::metadata(&path) {
            Err(_) => CacheState::Missing,
            // A local custom model was hashed when the catalogue was
            // resolved ([`crate::registry`]); its size stands for it here.
            Ok(m) if w.local.is_some() && m.len() == w.bytes => CacheState::Verified,
            Ok(m) if (w.bytes == 0 || m.len() == w.bytes) && sidecar_matches(&path, w.sha256) => CacheState::Verified,
            Ok(_) => CacheState::Unverified,
        }
    }

    /// Every entry of `catalogue` with its state: the manifest in order,
    /// then the custom entries.
    #[must_use]
    pub fn list(&self, catalogue: &crate::Catalogue) -> Vec<(&'static Preset, CacheState)> {
        catalogue.presets().into_iter().map(|p| (p, self.state(p))).collect()
    }

    /// Registers a local file as the preset's weights (a conversion made
    /// by hand, before the project publishes it): checks its size and
    /// sha256 against the manifest, then hard-links it into the cache (a
    /// copy across filesystems) and writes the sidecar. A file already in
    /// place is only verified.
    ///
    /// # Errors
    ///
    /// [`Error::Sha256Mismatch`] or [`Error::Invalid`] (size) when the file
    /// is not the pinned one, [`Error::Invalid`] for a custom model used in
    /// place, I/O errors.
    pub fn import(&self, preset: &Preset, src: &Path) -> Result<PathBuf> {
        let w = &preset.weights;
        if w.local.is_some() {
            return Err(Error::Invalid(format!("`{}` is a local file used in place; nothing to import", preset.name)));
        }
        let size = fs::metadata(src).map_err(|e| Error::io(format!("cannot read {}", src.display()), e))?.len();
        if w.bytes != 0 && size != w.bytes {
            return Err(Error::Invalid(format!(
                "{} is {size} bytes; preset `{}` pins {} bytes ({})",
                src.display(),
                preset.name,
                w.bytes,
                w.file_name
            )));
        }
        verify_file(src, w)?;
        let dest = self.weights_path(preset);
        if !same_file(src, &dest) {
            place(src, &dest)?;
        }
        write_sidecar(&dest, w.sha256)?;
        Ok(dest)
    }

    /// The verified weights path, hashing a hand-placed file once.
    ///
    /// # Errors
    ///
    /// [`Error::WeightsMissing`] when the file is absent (the message names
    /// `rueca models pull`), [`Error::Sha256Mismatch`] when it differs from
    /// the manifest.
    pub fn resolve(&self, preset: &Preset) -> Result<PathBuf> {
        let w = &preset.weights;
        let path = self.weights_path(preset);
        match self.state(preset) {
            CacheState::Verified => Ok(path),
            CacheState::Missing => {
                Err(Error::WeightsMissing { preset: preset.name.to_string(), path, url: w.url.to_string() })
            }
            CacheState::Unverified => {
                verify_file(&path, w)?;
                write_sidecar(&path, w.sha256)?;
                Ok(path)
            }
        }
    }

    /// Deletes the preset's directory. Returns whether anything was removed.
    ///
    /// # Errors
    ///
    /// I/O errors other than "not found"; [`Error::Invalid`] for a custom
    /// model used in place, which is not Rueca's to delete.
    pub fn remove(&self, preset: &Preset) -> Result<bool> {
        if preset.weights.local.is_some() {
            return Err(Error::Invalid(format!(
                "`{}` is a local file used in place; Rueca does not delete it",
                preset.name
            )));
        }
        let dir = self.preset_dir(preset);
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io(format!("cannot remove {}", dir.display()), e)),
        }
    }
}

#[cfg(not(feature = "embeddings"))]
impl ModelCache {
    /// Downloading needs the `embeddings` feature.
    ///
    /// # Errors
    ///
    /// Always [`Error::NoRuntime`].
    pub fn pull(&self, _preset: &Preset, _progress: Progress<'_>) -> Result<PathBuf> {
        Err(Error::NoRuntime)
    }
}

/// Hex sha256 of a file.
///
/// # Errors
///
/// When the file cannot be read.
pub fn sha256_file(path: &Path) -> Result<String> {
    let ctx = || format!("cannot read {}", path.display());
    let mut f = File::open(path).map_err(|e| Error::io(ctx(), e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::io(ctx(), e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

/// Lower-case hex of bytes.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Checks size and sha256 of a file against the manifest.
fn verify_file(path: &Path, w: &WeightsFile) -> Result<()> {
    let actual = sha256_file(path)?;
    if actual == w.sha256 {
        Ok(())
    } else {
        Err(Error::Sha256Mismatch { path: path.to_path_buf(), expected: w.sha256.to_string(), actual })
    }
}

/// Whether two paths name one file (after resolving links).
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

/// Puts `src` at `dest`: a hard link, or a copy across filesystems.
fn place(src: &Path, dest: &Path) -> Result<()> {
    let ctx = |what: &str| format!("cannot {what} {}", dest.display());
    let dir = dest.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir).map_err(|e| Error::io(ctx("create the directory of"), e))?;
    match fs::remove_file(dest) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(ctx("replace"), e)),
    }
    if fs::hard_link(src, dest).is_ok() {
        return Ok(());
    }
    let tmp = dir.join(format!(".import-{}.part", std::process::id()));
    fs::copy(src, &tmp).map_err(|e| Error::io(ctx("copy into"), e))?;
    fs::rename(&tmp, dest).map_err(|e| Error::io(ctx("rename into"), e))
}

fn sidecar_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".sha256");
    PathBuf::from(s)
}

fn sidecar_matches(path: &Path, sha256: &str) -> bool {
    fs::read_to_string(sidecar_path(path)).is_ok_and(|s| s.trim() == sha256)
}

pub(crate) fn write_sidecar(path: &Path, sha256: &str) -> Result<()> {
    let side = sidecar_path(path);
    let mut f = File::create(&side).map_err(|e| Error::io(format!("cannot write {}", side.display()), e))?;
    writeln!(f, "{sha256}").map_err(|e| Error::io(format!("cannot write {}", side.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::preset;

    #[test]
    fn missing_weights_name_the_pull_command() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelCache::new(dir.path());
        let p = preset("qwen3-0.6b-q8").unwrap();
        assert_eq!(cache.state(p), CacheState::Missing);
        let err = cache.resolve(p).unwrap_err().to_string();
        assert!(err.contains("rueca models pull qwen3-0.6b-q8"), "{err}");
        assert!(err.contains("RUECA_MODEL_DIR"), "{err}");
    }

    #[test]
    fn hand_placed_file_is_hashed_and_rejected_on_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelCache::new(dir.path());
        let p = preset("qwen3-0.6b-q8").unwrap();
        let path = cache.weights_path(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"not a model").unwrap();
        assert_eq!(cache.state(p), CacheState::Unverified);
        assert!(matches!(cache.resolve(p), Err(Error::Sha256Mismatch { .. })));
        assert!(cache.remove(p).unwrap());
        assert!(!cache.remove(p).unwrap());
    }

    #[test]
    fn import_checks_size_and_hash_then_links_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelCache::new(dir.path().join("models"));
        let p = preset("minilm-l6-22m").unwrap();
        let src = dir.path().join("mine.gguf");
        fs::write(&src, b"too small").unwrap();
        let err = cache.import(p, &src).unwrap_err().to_string();
        assert!(err.contains("9 bytes") && err.contains("pins 46226848 bytes"), "{err}");
        // A custom entry with a known file imports it.
        let body = crate::gguf::synthetic("bert", 8, 8, Some(1));
        fs::write(&src, &body).unwrap();
        let sha = sha256_file(&src).unwrap();
        let vars = move |k: &str| match k {
            crate::registry::MODEL_ENV => Some("https://example.org/tiny.gguf".to_string()),
            crate::registry::MODEL_SHA256_ENV => Some(sha.clone()),
            _ => None,
        };
        let custom = crate::Catalogue::resolve(&vars, Some(cache.root())).unwrap().env_model().unwrap();
        assert_eq!(cache.state(custom), CacheState::Missing);
        let dest = cache.import(custom, &src).unwrap();
        assert_eq!(dest, cache.root().join("custom-tiny").join("tiny.gguf"));
        assert_eq!((cache.state(custom), fs::read(&dest).unwrap()), (CacheState::Verified, body));
        assert_eq!(cache.import(custom, &dest).unwrap(), dest);
        fs::write(&src, b"another file").unwrap();
        assert!(matches!(cache.import(custom, &src), Err(Error::Sha256Mismatch { .. })));
    }

    #[test]
    fn a_local_custom_model_is_used_in_place_and_never_removed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mine.gguf");
        fs::write(&file, crate::gguf::synthetic("bert", 8, 8, Some(1))).unwrap();
        let path = file.to_string_lossy().into_owned();
        let vars = move |k: &str| (k == crate::registry::MODEL_ENV).then(|| path.clone());
        let p = crate::Catalogue::resolve(&vars, None).unwrap().env_model().unwrap();
        let cache = ModelCache::new(dir.path().join("models"));
        assert_eq!(cache.weights_path(p), fs::canonicalize(&file).unwrap());
        assert_eq!(cache.state(p), CacheState::Verified);
        assert_eq!(cache.resolve(p).unwrap(), fs::canonicalize(&file).unwrap());
        assert!(cache.remove(p).unwrap_err().to_string().contains("used in place"));
        assert!(cache.import(p, &file).unwrap_err().to_string().contains("nothing to import"));
        assert!(file.exists());
    }

    #[test]
    fn sha256_of_known_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(sha256_file(&f).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
