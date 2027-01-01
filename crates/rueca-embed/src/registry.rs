//! The model catalogue of a process (RFC 0007 §18.5): the built-in presets
//! plus the deployer's own models, chosen by environment.
//!
//! - **`RUECA_EMBED_MODEL`** is the short form: the path of a local GGUF
//!   embedder, or an `https://` URL with `RUECA_EMBED_MODEL_SHA256`. The
//!   entry is named `custom:<file stem>` and is the embedder in use, in
//!   place of `RUECA_EMBED_PRESET`. Width, context and pooling come from
//!   the GGUF metadata ([`crate::gguf`]); `RUECA_EMBED_INSTRUCTION` or
//!   `RUECA_EMBED_QUERY_PREFIX` say how a query is formatted,
//!   `RUECA_EMBED_DOCUMENT_PREFIX` what every document starts with, and
//!   `RUECA_EMBED_POOLING` the pooling when the file does not declare it.
//! - **`RUECA_MODELS_FILE`** is the full form: a TOML file of `[[model]]`
//!   entries with the manifest's fields, each selected by name
//!   (`custom:<name>`) like any preset.
//!
//!   ```toml
//!   [[model]]
//!   name = "acme-code-embed"        # used as custom:acme-code-embed
//!   role = "embedder"               # or "reranker"
//!   url = "https://models.acme.internal/acme-code-embed-q8.gguf"
//!   sha256 = "…"                    # required with `url`
//!   # path = "/models/acme.gguf"    # instead of `url`: used in place
//!   dims = 768
//!   pooling = "cls"                 # last | cls | mean
//!   query_prefix = "Represent this query for searching relevant code: "
//!   license = "Apache-2.0"
//!   ```
//!
//! A local file is used where it is; its sha256 is computed once and
//! recorded next to it (`<file>.rueca-sha256`, with the size and
//! modification time it was computed for). A URL is downloaded only by
//! `rueca models pull`, into the weights cache, and verified.
//!
//! Custom entries are [`Tier::Unmeasured`]: the project ships no number
//! for them and sets no floor (RFC 0004 §6).
//!
//! # Errors
//!
//! Every problem names the variable or the entry. The model of
//! `RUECA_EMBED_MODEL` is checked when the catalogue is resolved; an entry
//! of the models file that cannot be used is reported when it is chosen,
//! so one stale entry does not break the others.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;

use crate::cache::sha256_file;
use crate::config::{EMBED_ENV, EMBED_PRESET_ENV, EmbedEnv};
use crate::error::{Error, Result};
use crate::presets::{PRESETS, Pooling, Preset, PresetStatus, QueryStyle, Role, Tier, WeightsFile};

/// A local GGUF path or an `https://` URL: the embedder in use.
pub const MODEL_ENV: &str = "RUECA_EMBED_MODEL";
/// The sha256 of a `RUECA_EMBED_MODEL` URL (optional for a path, where it
/// is then checked).
pub const MODEL_SHA256_ENV: &str = "RUECA_EMBED_MODEL_SHA256";
/// Query instruction of the custom model (`Instruct: {instruction}\nQuery:`).
pub const INSTRUCTION_ENV: &str = "RUECA_EMBED_INSTRUCTION";
/// Fixed query prefix of the custom model.
pub const QUERY_PREFIX_ENV: &str = "RUECA_EMBED_QUERY_PREFIX";
/// Prefix of every document of the custom model (keyed).
pub const DOCUMENT_PREFIX_ENV: &str = "RUECA_EMBED_DOCUMENT_PREFIX";
/// Pooling of the custom model when its GGUF declares none.
pub const POOLING_ENV: &str = "RUECA_EMBED_POOLING";
/// A TOML file of extra catalogue entries.
pub const MODELS_FILE_ENV: &str = "RUECA_MODELS_FILE";
/// Prefix of every custom entry's name.
pub const CUSTOM_PREFIX: &str = "custom:";

/// The variables that only mean something with [`MODEL_ENV`].
const MODEL_MODIFIERS: [&str; 5] =
    [MODEL_SHA256_ENV, INSTRUCTION_ENV, QUERY_PREFIX_ENV, DOCUMENT_PREFIX_ENV, POOLING_ENV];

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelsFile {
    #[serde(default)]
    model: Vec<Entry>,
}

/// One `[[model]]` of the models file, or the model of the environment.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    role: Option<String>,
    path: Option<PathBuf>,
    url: Option<String>,
    sha256: Option<String>,
    bytes: Option<u64>,
    dims: Option<usize>,
    min_dims: Option<usize>,
    context: Option<usize>,
    pooling: Option<String>,
    instruction: Option<String>,
    query_prefix: Option<String>,
    document_prefix: Option<String>,
    license: Option<String>,
    model: Option<String>,
    quantization: Option<String>,
    note: Option<String>,
}

/// A custom entry: usable, or why not.
#[derive(Debug, Clone)]
struct Custom {
    name: String,
    entry: std::result::Result<&'static Preset, String>,
}

/// The built-in presets and the custom entries of one environment.
#[derive(Debug, Clone, Default)]
pub struct Catalogue {
    custom: Vec<Custom>,
    env_model: Option<&'static Preset>,
}

fn leak(s: impl Into<String>) -> &'static str {
    Box::leak(s.into().into_boxed_str())
}

fn invalid(origin: &str, what: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("{origin}: {what}"))
}

/// Whether `name` can follow `custom:` (and name a cache directory).
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The sha256 of a local model, from its record when the file still has
/// the size and modification time the record was made for.
fn local_sha256(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path).map_err(|e| Error::io(format!("cannot read {}", path.display()), e))?;
    let mtime =
        meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    let stamp = format!("{} {mtime}", meta.len());
    let mut record = path.as_os_str().to_owned();
    record.push(".rueca-sha256");
    let record = PathBuf::from(record);
    if let Ok(text) = std::fs::read_to_string(&record)
        && let Some((sha, rest)) = text.trim().split_once(' ')
        && rest == stamp
        && is_sha256(sha)
    {
        return Ok(sha.to_string());
    }
    let sha = sha256_file(path)?;
    // A read-only directory is fine: the file is hashed again next time.
    if let Err(e) = std::fs::write(&record, format!("{sha} {stamp}\n")) {
        tracing::debug!("cannot record the sha256 of {} ({e}); it is computed on every start", path.display());
    }
    Ok(sha)
}

/// The directory of a preset inside the weights cache: its name, with the
/// `:` of a custom entry replaced (it is not a portable file-name byte).
#[must_use]
pub fn cache_dir_name(preset: &Preset) -> String {
    preset.name.replace(':', "-")
}

/// What an entry says about itself, checked without touching its file:
/// role, declared pooling and query format.
fn structure(e: &Entry, origin: &str) -> Result<(Role, Option<Pooling>, QueryStyle)> {
    let role = match e.role.as_deref().map(str::trim) {
        None | Some("embedder") => Role::Embedder,
        Some("reranker") => Role::Reranker,
        Some(other) => return Err(invalid(origin, format!("role = `{other}`: expected `embedder` or `reranker`"))),
    };
    let pooling = match e.pooling.as_deref() {
        None => None,
        Some(p) => Some(
            Pooling::parse(p)
                .ok_or_else(|| invalid(origin, format!("pooling = `{p}`: expected `last`, `cls` or `mean`")))?,
        ),
    };
    let query = match (&e.instruction, &e.query_prefix) {
        (Some(_), Some(_)) => {
            return Err(invalid(origin, "both an instruction and a query prefix are set: a model takes one"));
        }
        (Some(i), None) => QueryStyle::Instruct { instruction: leak(i.clone()) },
        (None, p) => QueryStyle::Prefix { prefix: leak(p.clone().unwrap_or_default()) },
    };
    if let Some(sha) = &e.sha256
        && !is_sha256(sha)
    {
        return Err(invalid(origin, format!("sha256 = `{sha}`: expected 64 lower-case hexadecimal digits")));
    }
    match (&e.path, &e.url) {
        (Some(_), Some(_)) => Err(invalid(origin, "both `path` and `url` are set: a model has one source")),
        (None, None) => Err(invalid(origin, "neither `path` nor `url` is set")),
        (None, Some(u)) if !u.starts_with("https://") || url_file(u).is_empty() => {
            Err(invalid(origin, format!("url = `{u}`: expected an https:// URL of a file")))
        }
        (None, Some(_)) if e.sha256.is_none() => {
            Err(invalid(origin, "a `url` needs its `sha256`: a download is always verified"))
        }
        _ => Ok((role, pooling, query)),
    }
}

/// The file name a URL ends with.
fn url_file(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url).rsplit('/').next().unwrap_or_default()
}

/// Where a custom entry's bytes are.
struct Source {
    file_name: String,
    url: String,
    /// A local file used in place.
    local: Option<PathBuf>,
    /// The file to read metadata from: the local one, or the cache's once
    /// `rueca models pull` downloaded the URL.
    present: Option<PathBuf>,
}

/// Locates the file of an entry whose [`structure`] is valid.
fn locate(e: &Entry, origin: &str, name: &str, base: Option<&Path>, models_dir: Option<&Path>) -> Result<Source> {
    let Some(p) = &e.path else {
        let url = e.url.clone().unwrap_or_default();
        let file_name = url_file(&url).to_string();
        let present = models_dir.map(|d| d.join(name.replace(':', "-")).join(&file_name)).filter(|p| p.is_file());
        return Ok(Source { file_name, url, local: None, present });
    };
    let p = match base {
        Some(dir) if p.is_relative() => dir.join(p),
        _ => p.clone(),
    };
    if !p.is_file() {
        return Err(invalid(origin, format!("{} is not a file", p.display())));
    }
    let p = std::fs::canonicalize(&p).unwrap_or(p);
    let file_name = p.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    Ok(Source { file_name, url: String::new(), local: Some(p.clone()), present: Some(p) })
}

/// The sha256 of an entry: computed for a local file (and checked against
/// a declared one), as declared for a URL.
fn checked_sha256(e: &Entry, origin: &str, local: Option<&Path>) -> Result<String> {
    let Some(p) = local else { return Ok(e.sha256.clone().unwrap_or_default()) };
    let actual = local_sha256(p).map_err(|err| invalid(origin, err))?;
    match &e.sha256 {
        Some(declared) if *declared != actual => {
            Err(invalid(origin, Error::Sha256Mismatch { path: p.to_path_buf(), expected: declared.clone(), actual }))
        }
        _ => Ok(actual),
    }
}

/// A value the entry declares and the file declares too: they must agree.
fn agree<T: PartialEq + Copy>(declared: Option<T>, file: Option<T>) -> std::result::Result<Option<T>, (T, T)> {
    match (declared, file) {
        (Some(d), Some(f)) if d != f => Err((d, f)),
        _ => Ok(declared.or(file)),
    }
}

/// Width and pooling of an entry: declared, read from its file, or
/// unknown (`None`) for a `url` entry that is not pulled yet.
fn shape(
    e: &Entry,
    origin: &str,
    declared_pooling: Option<Pooling>,
    gguf: Option<&crate::gguf::GgufMeta>,
    embedder: bool,
) -> Result<(Option<usize>, Option<Pooling>)> {
    let dims = agree(e.dims, gguf.and_then(|g| g.dims))
        .map_err(|(d, f)| invalid(origin, format!("dims = {d}, but the GGUF's embedding width is {f}")))?;
    let pooling = agree(declared_pooling, gguf.and_then(|g| g.pooling)).map_err(|(d, f)| {
        invalid(origin, format!("pooling = `{}`, but the GGUF declares `{}`", d.as_str(), f.as_str()))
    })?;
    if embedder && gguf.is_some() {
        if dims.is_none() {
            return Err(invalid(origin, "the GGUF declares no embedding width; set `dims`"));
        }
        if pooling.is_none() {
            let how = if origin == MODEL_ENV { POOLING_ENV } else { "`pooling`" };
            return Err(invalid(origin, format!("the GGUF declares no pooling: set {how} to `last`, `cls` or `mean`")));
        }
    }
    Ok((dims, pooling))
}

/// Builds the preset of a custom entry. `origin` names the variable (and
/// entry) for errors; `base` resolves a relative `path`; `models_dir` is
/// the weights cache, where a `url` entry's file is once pulled.
fn build(e: &Entry, origin: &str, base: Option<&Path>, models_dir: Option<&Path>) -> Result<Preset> {
    let name = format!("{CUSTOM_PREFIX}{}", e.name);
    let (role, declared_pooling, query) = structure(e, origin)?;
    let source = locate(e, origin, &name, base, models_dir)?;
    let gguf = match &source.present {
        Some(p) => Some(crate::gguf::read(p).map_err(|err| invalid(origin, err))?),
        None => None,
    };
    let g = gguf.as_ref();
    let sha256 = checked_sha256(e, origin, source.local.as_deref())?;
    let (dims, pooling) = shape(e, origin, declared_pooling, g, role == Role::Embedder)?;
    // A `url` entry not pulled yet may leave these unknown (0): it can be
    // listed and pulled, and using it names `rueca models pull`.
    let dims = dims.unwrap_or(0);
    let unknown_context = if g.is_some() { crate::DEFAULT_MAX_TOKENS } else { 0 };
    let context = e.context.or(g.and_then(|g| g.context)).unwrap_or(unknown_context);
    let min_dims = e.min_dims.unwrap_or(dims);
    if min_dims > dims || (dims > 0 && min_dims == 0) {
        return Err(invalid(origin, format!("min_dims = {min_dims} is outside 1..={dims}")));
    }
    let bytes = match &source.local {
        Some(p) => std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
        None => e.bytes.unwrap_or(0),
    };
    let text = |declared: &Option<String>, file: Option<&String>, default: &str| {
        leak(declared.clone().or_else(|| file.cloned()).unwrap_or_else(|| default.to_string()))
    };
    Ok(Preset {
        name: leak(name),
        model: text(&e.model, g.and_then(|g| g.name.as_ref()), &e.name),
        revision: "",
        license: text(&e.license, g.and_then(|g| g.license.as_ref()), "unknown"),
        role,
        tier: Tier::Unmeasured,
        cpu_tokens_per_s: None,
        status: PresetStatus::Available,
        quantization: text(&e.quantization, g.and_then(|g| g.quantization.as_ref()), "unknown"),
        dims,
        min_dims,
        context,
        pooling: pooling.unwrap_or(Pooling::Mean),
        query,
        document_prefix: leak(e.document_prefix.clone().unwrap_or_default()),
        weights: WeightsFile {
            file_name: leak(source.file_name),
            url: leak(source.url),
            sha256: leak(sha256),
            bytes,
            local: source.local.map(|p| leak(p.to_string_lossy())),
        },
        note: leak(e.note.clone().unwrap_or_else(|| format!("custom model ({origin})"))),
    })
}

/// The entry of `RUECA_EMBED_MODEL`.
fn env_entry(value: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<Entry> {
    let is_url = value.contains("://");
    let last = value.split(['?', '#']).next().unwrap_or(value).rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = last.strip_suffix(".gguf").unwrap_or(last);
    let name: String =
        stem.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    if name.is_empty() {
        return Err(invalid(MODEL_ENV, format!("`{value}` names no file")));
    }
    Ok(Entry {
        name,
        path: (!is_url).then(|| PathBuf::from(value)),
        url: is_url.then(|| value.to_string()),
        sha256: var(MODEL_SHA256_ENV).map(|s| s.to_ascii_lowercase()),
        pooling: var(POOLING_ENV),
        instruction: var(INSTRUCTION_ENV),
        query_prefix: var(QUERY_PREFIX_ENV),
        document_prefix: var(DOCUMENT_PREFIX_ENV),
        ..Entry::default()
    })
}

impl Catalogue {
    /// The built-in presets only.
    #[must_use]
    pub fn builtin() -> Catalogue {
        Catalogue::default()
    }

    /// The catalogue of an environment: `get` reads a variable,
    /// `models_dir` is the weights cache (where a pulled `url` entry is).
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the variable: an unreadable or malformed
    /// models file, two entries of one name, `RUECA_EMBED_MODEL` together
    /// with a preset variable, a custom model that is missing, is not a
    /// GGUF file, differs from its declared sha256 or width, or declares
    /// no pooling.
    pub fn resolve(get: &dyn Fn(&str) -> Option<String>, models_dir: Option<&Path>) -> Result<Catalogue> {
        // Prefixes are text a model sees: only an unset variable is "none".
        let raw = |k: &str| get(k).filter(|v| !v.is_empty());
        let var = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let mut out = Catalogue::default();
        if let Some(file) = var(MODELS_FILE_ENV) {
            out.add_file(Path::new(&file), models_dir)?;
        }
        let Some(model) = var(MODEL_ENV) else {
            if let Some(k) = MODEL_MODIFIERS.iter().find(|k| raw(k).is_some()) {
                return Err(Error::Invalid(format!("{k} is set without {MODEL_ENV}: it describes that model")));
            }
            return Ok(out);
        };
        if var(EMBED_PRESET_ENV).is_some() {
            return Err(Error::Invalid(format!(
                "{EMBED_PRESET_ENV} and {MODEL_ENV} are both set: choose a preset or a model file"
            )));
        }
        if let EmbedEnv::Preset(p) = EmbedEnv::parse(get(EMBED_ENV).as_deref()) {
            return Err(Error::Invalid(format!(
                "{EMBED_ENV}={p} names a preset and {MODEL_ENV} a model file: \
                 set {EMBED_ENV}=1 to embed with the model file"
            )));
        }
        let text = |k: &str| if k == MODEL_SHA256_ENV || k == POOLING_ENV { var(k) } else { raw(k) };
        let entry = env_entry(&model, &text)?;
        if out.custom.iter().any(|c| c.name == entry.name) {
            return Err(invalid(
                MODEL_ENV,
                format!("`{CUSTOM_PREFIX}{}` is also an entry of {MODELS_FILE_ENV}", entry.name),
            ));
        }
        let preset: &'static Preset = Box::leak(Box::new(build(&entry, MODEL_ENV, None, models_dir)?));
        if preset.role != Role::Embedder {
            return Err(invalid(MODEL_ENV, "not an embedder"));
        }
        out.custom.push(Custom { name: entry.name, entry: Ok(preset) });
        out.env_model = Some(preset);
        Ok(out)
    }

    fn add_file(&mut self, file: &Path, models_dir: Option<&Path>) -> Result<()> {
        let origin = format!("{MODELS_FILE_ENV} ({})", file.display());
        let text = std::fs::read_to_string(file).map_err(|e| invalid(&origin, format!("cannot read it: {e}")))?;
        let parsed: ModelsFile = toml::from_str(&text).map_err(|e| invalid(&origin, e))?;
        let base = file.parent().filter(|p| !p.as_os_str().is_empty());
        for e in parsed.model {
            let entry_origin = format!("{origin}, model `{}`", e.name);
            if !valid_name(&e.name) {
                return Err(invalid(&origin, format!("name = `{}`: use letters, digits, `.`, `_` and `-`", e.name)));
            }
            if self.custom.iter().any(|c| c.name == e.name) {
                return Err(invalid(&origin, format!("two models are named `{}`", e.name)));
            }
            // What is wrong with the file itself fails now; what is wrong
            // with one model's weights fails when that model is chosen.
            structure(&e, &entry_origin)?;
            let entry = match build(&e, &entry_origin, base, models_dir) {
                Ok(p) => Ok(&*Box::leak(Box::new(p))),
                Err(Error::Invalid(m)) => Err(m),
                Err(err) => Err(err.to_string()),
            };
            self.custom.push(Custom { name: e.name, entry });
        }
        Ok(())
    }

    /// Every usable entry: the built-in presets, then the custom ones.
    #[must_use]
    pub fn presets(&self) -> Vec<&'static Preset> {
        PRESETS.iter().chain(self.custom.iter().filter_map(|c| c.entry.as_ref().ok().copied())).collect()
    }

    /// The custom entries that cannot be used, with the reason.
    #[must_use]
    pub fn broken(&self) -> Vec<(String, &str)> {
        self.custom
            .iter()
            .filter_map(|c| c.entry.as_ref().err().map(|e| (format!("{CUSTOM_PREFIX}{}", c.name), e.as_str())))
            .collect()
    }

    /// The model of `RUECA_EMBED_MODEL`, when set: the embedder in use.
    #[must_use]
    pub fn env_model(&self) -> Option<&'static Preset> {
        self.env_model
    }

    /// Finds an entry by name.
    ///
    /// # Errors
    ///
    /// [`Error::UnknownPreset`] listing the names, or why a custom entry
    /// of that name cannot be used.
    pub fn get(&self, name: &str) -> Result<&'static Preset> {
        if let Some(p) = PRESETS.iter().find(|p| p.name == name) {
            return Ok(p);
        }
        match name.strip_prefix(CUSTOM_PREFIX).and_then(|n| self.custom.iter().find(|c| c.name == n)) {
            Some(Custom { entry: Ok(p), .. }) => Ok(p),
            Some(Custom { entry: Err(e), .. }) => Err(Error::Invalid(e.clone())),
            None => Err(Error::UnknownPreset {
                name: name.to_string(),
                known: self.presets().iter().map(|p| p.name).collect::<Vec<_>>().join(", "),
                hint: if name.starts_with(CUSTOM_PREFIX) {
                    format!(
                        "; a custom model is declared with {MODEL_ENV} or {MODELS_FILE_ENV}, \
                         in every process that uses it"
                    )
                } else {
                    String::new()
                },
            }),
        }
    }

    /// Finds an embedder by name.
    ///
    /// # Errors
    ///
    /// As [`Catalogue::get`], or [`Error::Invalid`] for an entry of
    /// another role.
    pub fn embedder(&self, name: &str) -> Result<&'static Preset> {
        let p = self.get(name)?;
        if p.role != Role::Embedder {
            return Err(Error::Invalid(format!(
                "preset `{name}` is a {}, not an embedder; `rueca models list` shows the roles",
                p.role.as_str()
            )));
        }
        Ok(p)
    }

    /// Finds a reranker by name.
    ///
    /// # Errors
    ///
    /// As [`Catalogue::get`], or [`Error::Invalid`] for an entry of
    /// another role.
    pub fn reranker(&self, name: &str) -> Result<&'static Preset> {
        crate::rerank::as_reranker(self.get(name)?)
    }
}

static CATALOGUE: OnceLock<std::result::Result<Catalogue, String>> = OnceLock::new();

/// Makes `catalogue` the process's, unless one is already in place (the
/// first use of [`catalogue`] resolves one from the environment). Returns
/// whether it was installed.
pub fn install(catalogue: Catalogue) -> bool {
    CATALOGUE.set(Ok(catalogue)).is_ok()
}

/// The process's catalogue: resolved once from the environment, with the
/// weights cache of `$RUECA_MODEL_DIR` when that is set. A command that
/// knows its store resolves and [`install`]s its own first, so that a
/// pulled `url` entry is found in `<store>/models` too.
///
/// # Errors
///
/// What [`Catalogue::resolve`] reported, on every call.
pub fn catalogue() -> Result<&'static Catalogue> {
    CATALOGUE
        .get_or_init(|| {
            let dir = std::env::var_os(crate::MODEL_DIR_ENV).filter(|d| !d.is_empty()).map(PathBuf::from);
            Catalogue::resolve(&|k| std::env::var(k).ok(), dir.as_deref()).map_err(|e| match e {
                Error::Invalid(m) => m,
                other => other.to_string(),
            })
        })
        .as_ref()
        .map_err(|e| Error::Invalid(e.clone()))
}

/// The preset the environment names: the model of `RUECA_EMBED_MODEL`,
/// else `RUECA_EMBED_PRESET` (which does not enable embedding).
///
/// # Errors
///
/// As [`catalogue`].
pub fn env_preset() -> Result<Option<String>> {
    if let Some(p) = catalogue()?.env_model() {
        return Ok(Some(p.name.to_string()));
    }
    Ok(std::env::var(EMBED_PRESET_ENV).ok().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::gguf::synthetic;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
        move |k| map.get(k).cloned()
    }

    fn err(pairs: &[(&str, &str)]) -> String {
        Catalogue::resolve(&env(pairs), None).unwrap_err().to_string()
    }

    fn model(dir: &Path, name: &str, bytes: &[u8]) -> String {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn no_variable_is_the_builtin_catalogue() {
        let c = Catalogue::resolve(&env(&[]), None).unwrap();
        assert_eq!(c.presets().len(), PRESETS.len());
        assert!(c.env_model().is_none() && c.broken().is_empty());
        let e = c.get("nope").unwrap_err().to_string();
        assert!(
            e.contains("unknown preset `nope`") && e.contains("qwen3-0.6b-q8") && e.contains("minilm-l6-22m"),
            "{e}"
        );
        assert!(c.get("custom:x").unwrap_err().to_string().contains(MODEL_ENV));
    }

    #[test]
    fn a_local_file_becomes_the_model_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = model(dir.path(), "My Model.v2.gguf", &synthetic("bert", 384, 512, Some(2)));
        let c = Catalogue::resolve(
            &env(&[(MODEL_ENV, &path), (QUERY_PREFIX_ENV, "query: "), (DOCUMENT_PREFIX_ENV, "passage: ")]),
            None,
        )
        .unwrap();
        let p = c.env_model().unwrap();
        assert_eq!(p.name, "custom:My-Model.v2");
        assert_eq!((p.dims, p.min_dims, p.context, p.pooling), (384, 384, 512, Pooling::Cls));
        assert_eq!((p.tier, p.role, p.quantization), (Tier::Unmeasured, Role::Embedder, "Q8_0"));
        assert_eq!(p.query, QueryStyle::Prefix { prefix: "query: " });
        assert_eq!(p.document_prefix, "passage: ");
        assert_eq!(p.weights.sha256, sha256_file(Path::new(&path)).unwrap());
        assert_eq!(p.weights.local.map(Path::new), std::fs::canonicalize(&path).ok().as_deref());
        assert_eq!(c.get("custom:My-Model.v2").unwrap().name, p.name);
        assert_eq!(cache_dir_name(p), "custom-My-Model.v2");
        // The sha256 is recorded, and recomputed when the file changes.
        let record = format!("{path}.rueca-sha256");
        assert!(std::fs::read_to_string(&record).unwrap().starts_with(p.weights.sha256));
        std::fs::write(&path, synthetic("bert", 768, 512, Some(2))).unwrap();
        let again = Catalogue::resolve(&env(&[(MODEL_ENV, &path)]), None).unwrap();
        assert_ne!(again.env_model().unwrap().weights.sha256, p.weights.sha256);
        assert_eq!(again.env_model().unwrap().dims, 768);
    }

    #[test]
    fn an_instruction_makes_an_instruct_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = model(dir.path(), "m.gguf", &synthetic("qwen3", 1024, 32_768, Some(3)));
        let c = Catalogue::resolve(&env(&[(MODEL_ENV, &path), (INSTRUCTION_ENV, "Find the code")]), None).unwrap();
        let p = c.env_model().unwrap();
        assert_eq!(p.query, QueryStyle::Instruct { instruction: "Find the code" });
        assert_eq!(crate::EmbedOptions::default().query_prefix(p), "Instruct: Find the code\nQuery:");
    }

    /// Every way `RUECA_EMBED_MODEL` can be wrong names the problem.
    #[test]
    fn a_bad_model_spec_names_the_problem() {
        let dir = tempfile::tempdir().unwrap();
        let good = model(dir.path(), "good.gguf", &synthetic("bert", 384, 512, Some(1)));
        let unpooled = model(dir.path(), "unpooled.gguf", &synthetic("bert", 384, 512, None));
        let junk = model(dir.path(), "junk.gguf", b"not a model at all");
        let missing = dir.path().join("missing.gguf").to_string_lossy().into_owned();

        let e = err(&[(MODEL_ENV, &missing)]);
        assert!(e.contains(MODEL_ENV) && e.contains("is not a file"), "{e}");
        let e = err(&[(MODEL_ENV, &junk)]);
        assert!(e.contains(MODEL_ENV) && e.contains("not a GGUF file"), "{e}");
        let e = err(&[(MODEL_ENV, &unpooled)]);
        assert!(e.contains("declares no pooling") && e.contains(POOLING_ENV), "{e}");
        let e = err(&[(MODEL_ENV, &unpooled), (POOLING_ENV, "max")]);
        assert!(e.contains("pooling = `max`") && e.contains("`last`, `cls` or `mean`"), "{e}");
        let e = err(&[(MODEL_ENV, &good), (POOLING_ENV, "cls")]);
        assert!(e.contains("pooling = `cls`, but the GGUF declares `mean`"), "{e}");
        let e = err(&[(MODEL_ENV, &good), (MODEL_SHA256_ENV, &"0".repeat(64))]);
        assert!(e.contains("sha256 mismatch") && e.contains(&"0".repeat(64)), "{e}");
        let e = err(&[(MODEL_ENV, &good), (MODEL_SHA256_ENV, "abc")]);
        assert!(e.contains("64 lower-case hexadecimal digits"), "{e}");
        let e = err(&[(MODEL_ENV, &good), (INSTRUCTION_ENV, "a"), (QUERY_PREFIX_ENV, "b")]);
        assert!(e.contains("both an instruction and a query prefix"), "{e}");
        let e = err(&[(MODEL_ENV, &good), (EMBED_PRESET_ENV, "qwen3-0.6b-q8")]);
        assert!(e.contains(EMBED_PRESET_ENV) && e.contains(MODEL_ENV) && e.contains("both set"), "{e}");
        let e = err(&[(MODEL_ENV, &good), (EMBED_ENV, "minilm-l6-22m")]);
        assert!(e.contains("RUECA_EMBED=minilm-l6-22m") && e.contains("RUECA_EMBED=1"), "{e}");
        let e = err(&[(QUERY_PREFIX_ENV, "query: ")]);
        assert!(e.contains(QUERY_PREFIX_ENV) && e.contains("without RUECA_EMBED_MODEL"), "{e}");
        let e = err(&[(MODEL_ENV, "https://example.org/m.gguf")]);
        assert!(e.contains("needs its `sha256`"), "{e}");
        let e = err(&[(MODEL_ENV, "http://example.org/m.gguf"), (MODEL_SHA256_ENV, &"a".repeat(64))]);
        assert!(e.contains("expected an https:// URL"), "{e}");
        // The good file alone is fine, also with its own pooling repeated.
        assert!(Catalogue::resolve(&env(&[(MODEL_ENV, &good), (POOLING_ENV, "mean")]), None).is_ok());
        assert!(Catalogue::resolve(&env(&[(MODEL_ENV, &unpooled), (POOLING_ENV, "last")]), None).is_ok());
    }

    #[test]
    fn a_url_model_is_usable_once_pulled() {
        let models = tempfile::tempdir().unwrap();
        let sha = "a".repeat(64);
        let vars =
            [(MODEL_ENV, "https://example.org/dir/acme-q8.gguf?download=true"), (MODEL_SHA256_ENV, sha.as_str())];
        let c = Catalogue::resolve(&env(&vars), Some(models.path())).unwrap();
        let p = c.env_model().unwrap();
        assert_eq!((p.name, p.dims, p.weights.file_name), ("custom:acme-q8", 0, "acme-q8.gguf"));
        assert_eq!((p.weights.url, p.weights.sha256, p.weights.local), (vars[0].1, sha.as_str(), None));
        // Using it before the pull names the pull.
        let e = crate::EmbedOptions::default().output_dims(p).unwrap_err().to_string();
        assert!(e.contains("rueca models pull custom:acme-q8"), "{e}");
        // Once the file is in the cache its metadata is read.
        let dir = models.path().join("custom-acme-q8");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("acme-q8.gguf"), synthetic("bert", 256, 1024, Some(2))).unwrap();
        let c = Catalogue::resolve(&env(&vars), Some(models.path())).unwrap();
        let p = c.env_model().unwrap();
        assert_eq!((p.dims, p.context, p.pooling), (256, 1024, Pooling::Cls));
    }

    #[test]
    fn the_models_file_adds_entries_selected_by_name() {
        let dir = tempfile::tempdir().unwrap();
        model(dir.path(), "local.gguf", &synthetic("bert", 384, 512, Some(1)));
        let file = dir.path().join("models.toml");
        std::fs::write(
            &file,
            format!(
                "[[model]]\nname = \"acme-code-embed\"\nrole = \"embedder\"\n\
                 url = \"https://models.acme.internal/acme-code-embed-q8.gguf\"\nsha256 = \"{}\"\n\
                 dims = 768\npooling = \"cls\"\ncontext = 8192\nbytes = 10\n\
                 query_prefix = \"Represent this query for searching relevant code: \"\nlicense = \"Apache-2.0\"\n\n\
                 [[model]]\nname = \"local\"\npath = \"local.gguf\"\nmin_dims = 64\n\n\
                 [[model]]\nname = \"gone\"\npath = \"gone.gguf\"\n\n\
                 [[model]]\nname = \"judge\"\nrole = \"reranker\"\npath = \"local.gguf\"\n",
                "b".repeat(64)
            ),
        )
        .unwrap();
        let file = file.to_string_lossy().into_owned();
        let c = Catalogue::resolve(&env(&[(MODELS_FILE_ENV, &file)]), None).unwrap();
        assert!(c.env_model().is_none());
        let acme = c.embedder("custom:acme-code-embed").unwrap();
        assert_eq!((acme.dims, acme.pooling, acme.context, acme.license), (768, Pooling::Cls, 8192, "Apache-2.0"));
        assert_eq!(acme.weights.bytes, 10);
        let local = c.embedder("custom:local").unwrap();
        assert_eq!((local.dims, local.min_dims, local.pooling), (384, 64, Pooling::Mean));
        // A relative path is relative to the file.
        assert!(local.weights.local.unwrap().ends_with("local.gguf"));
        // A stale entry is reported when chosen, and listed as broken.
        let e = c.get("custom:gone").unwrap_err().to_string();
        assert!(e.contains(MODELS_FILE_ENV) && e.contains("model `gone`") && e.contains("is not a file"), "{e}");
        assert_eq!(c.broken().len(), 1);
        // A reranker is in the catalogue and cannot be the embedder.
        assert_eq!(c.get("custom:judge").unwrap().role, Role::Reranker);
        let e = c.embedder("custom:judge").unwrap_err().to_string();
        assert!(e.contains("is a reranker, not an embedder"), "{e}");
        assert_eq!(c.presets().len(), PRESETS.len() + 3);
    }

    #[test]
    fn a_bad_models_file_names_the_problem() {
        let dir = tempfile::tempdir().unwrap();
        model(dir.path(), "m.gguf", &synthetic("bert", 384, 512, Some(1)));
        let check = |body: &str, needle: &str| {
            let file = dir.path().join("models.toml");
            std::fs::write(&file, body).unwrap();
            let e = err(&[(MODELS_FILE_ENV, &file.to_string_lossy())]);
            assert!(e.contains(MODELS_FILE_ENV) && e.contains(needle), "{body:?}: {e}");
        };
        check("[[model]]\nname = \"a\"\npath = \"m.gguf\"\nbogus = 1\n", "unknown field `bogus`");
        check("[[model]]\npath = \"m.gguf\"\n", "missing field `name`");
        check("[[model]]\nname = \"a b\"\npath = \"m.gguf\"\n", "name = `a b`");
        check("[[model]]\nname = \"a\"\npath = \"m.gguf\"\n[[model]]\nname = \"a\"\npath = \"m.gguf\"\n", "two models");
        check("[[model]]\nname = \"a\"\n", "neither `path` nor `url`");
        check("[[model]]\nname = \"a\"\npath = \"m.gguf\"\nurl = \"https://x/y.gguf\"\n", "both `path` and `url`");
        check("[[model]]\nname = \"a\"\nurl = \"https://x/y.gguf\"\n", "needs its `sha256`");
        check("[[model]]\nname = \"a\"\npath = \"m.gguf\"\nrole = \"judge\"\n", "role = `judge`");
        check("[[model]]\nname = \"a\"\npath = \"m.gguf\"\npooling = \"sum\"\n", "pooling = `sum`");
        let e = err(&[(MODELS_FILE_ENV, &dir.path().join("none.toml").to_string_lossy())]);
        assert!(e.contains(MODELS_FILE_ENV) && e.contains("cannot read it"), "{e}");
        // Width declared against the file's.
        let file = dir.path().join("models.toml");
        std::fs::write(&file, "[[model]]\nname = \"a\"\npath = \"m.gguf\"\ndims = 768\n").unwrap();
        let c = Catalogue::resolve(&env(&[(MODELS_FILE_ENV, &file.to_string_lossy())]), None).unwrap();
        let e = c.get("custom:a").unwrap_err().to_string();
        assert!(e.contains("dims = 768, but the GGUF's embedding width is 384"), "{e}");
        // The same name from both variables.
        std::fs::write(&file, "[[model]]\nname = \"m\"\npath = \"m.gguf\"\n").unwrap();
        let both = [
            (MODELS_FILE_ENV, file.to_string_lossy().into_owned()),
            (MODEL_ENV, dir.path().join("m.gguf").to_string_lossy().into_owned()),
        ];
        let pairs: Vec<(&str, &str)> = both.iter().map(|(k, v)| (*k, v.as_str())).collect();
        assert!(err(&pairs).contains("is also an entry of RUECA_MODELS_FILE"));
    }
}
