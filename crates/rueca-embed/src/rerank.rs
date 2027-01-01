//! Rerankers (RFC 0007 §7.5): a second stage that scores each candidate
//! against the query. Off unless the deployer turns it on (`RUECA_RERANK`).
//!
//! - [`Reranker`] is the trait; `backend::rerank::LlamaReranker` runs
//!   Qwen3-Reranker on llama.cpp (feature `embeddings`), and
//!   `endpoint::EndpointReranker` calls a rerank API.
//! - [`RerankOptions`] holds how one is loaded: the document budget, the
//!   threads and the backend. At query time both come from the query
//!   budget ([`crate::budget::Settings::query`]): the CPU with a few
//!   threads unless `RUECA_EMBED_QUERY_BACKEND=auto`.
//! - A reranker's [`Reranker::model_key`] says what its scores can be
//!   compared with: weights, prompt format, instruction and budget.

use crate::config::{EmbedEnv, RetrievalConfig};
use crate::error::{Error, Result};
use crate::presets::{Preset, QueryStyle, Role};

/// Turns the reranker stage on: `1` / `true` / `on` / `yes`, or a reranker
/// preset name; `0`, empty, `false`, `off`, `no` leave it off.
pub const RERANK_ENV: &str = "RUECA_RERANK";
/// The reranker preset (it does not turn the stage on).
pub const RERANK_PRESET_ENV: &str = "RUECA_RERANK_PRESET";
/// Candidates the reranker scores.
pub const RERANK_K_ENV: &str = "RUECA_RERANK_K";

/// Default candidates the reranker scores (RFC 0007 §7.5).
pub const DEFAULT_RERANK_K: usize = 50;
/// Most candidates the reranker scores.
pub const MAX_RERANK_K: usize = 200;

/// The reranker stage as the deployer configured it: environment over
/// `[retrieval]` of `<store>/rueca.toml`. Off unless asked for, in every
/// mode (RFC 0007 §18.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankSettings {
    /// Whether `search_symbols` reranks.
    pub on: bool,
    /// Candidates scored.
    pub k: usize,
    /// The preset; `None` is the first reranker of the catalogue whose
    /// weights are in the cache.
    pub preset: Option<String>,
    /// A reranker endpoint in place of local weights
    /// (`RUECA_RERANK_ENDPOINT`, RFC 0007 §18.6); it needs `allow_remote`.
    pub endpoint: Option<crate::EndpointConfig>,
}

impl Default for RerankSettings {
    fn default() -> Self {
        RerankSettings { on: false, k: DEFAULT_RERANK_K, preset: None, endpoint: None }
    }
}

impl RerankSettings {
    /// The settings from `get` (the environment) over `config`. With the
    /// stage off, they are the defaults whatever else is set: the other
    /// variables and keys are read, and checked, only when it is on.
    ///
    /// # Errors
    ///
    /// With the stage on, [`Error::Invalid`] naming the variable or key: a candidate count
    /// outside `1..=200`, an endpoint that is not fully declared
    /// ([`crate::EndpointConfig::resolve`]), an endpoint together with a
    /// preset variable.
    pub fn resolve(config: &RetrievalConfig, get: &dyn Fn(&str) -> Option<String>) -> Result<RerankSettings> {
        let var = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (on, named) = match get(RERANK_ENV) {
            None => (config.rerank.unwrap_or(false), None),
            Some(v) => match EmbedEnv::parse(Some(&v)) {
                EmbedEnv::Off => (false, None),
                EmbedEnv::On => (true, None),
                EmbedEnv::Preset(p) => (true, Some(p)),
            },
        };
        // Off: nothing else is read, so a stale variable of a stage that
        // does not run cannot change an answer.
        if !on {
            return Ok(RerankSettings::default());
        }
        let in_range = |k: &usize| (1..=MAX_RERANK_K).contains(k);
        let k = match var(RERANK_K_ENV) {
            Some(v) => Some(v.parse::<usize>().ok().filter(in_range).ok_or_else(|| {
                Error::Invalid(format!("{RERANK_K_ENV} = `{v}`: expected an integer within 1..={MAX_RERANK_K}"))
            })?),
            None => config.rerank_k,
        };
        if k.is_some_and(|k| !in_range(&k)) {
            return Err(Error::Invalid(format!("[retrieval] rerank_k: expected an integer within 1..={MAX_RERANK_K}")));
        }
        let file_preset = config.rerank_preset.clone().filter(|p| !p.trim().is_empty());
        let endpoint = crate::EndpointConfig::resolve(get, crate::endpoint::RERANK_ENDPOINT_ENV)?;
        let env_preset = named.or_else(|| var(RERANK_PRESET_ENV));
        if let (Some(p), Some(_)) = (&env_preset, &endpoint) {
            return Err(Error::Invalid(format!(
                "{} is set and `{p}` names a local reranker: choose the endpoint or the preset",
                crate::endpoint::RERANK_ENDPOINT_ENV
            )));
        }
        Ok(RerankSettings { on, k: k.unwrap_or(DEFAULT_RERANK_K), preset: env_preset.or(file_preset), endpoint })
    }

    /// [`RerankSettings::resolve`] from the process environment and
    /// `<store>/rueca.toml`.
    ///
    /// # Errors
    ///
    /// As [`RerankSettings::resolve`]. A configuration file that cannot be
    /// read counts as an empty one, as it does for the fusion parameters:
    /// the stage is then off unless the environment turns it on.
    pub fn load(store: &std::path::Path) -> Result<RerankSettings> {
        let config = RetrievalConfig::load(store).unwrap_or_default();
        RerankSettings::resolve(&config, &|k| std::env::var(k).ok())
    }
}

/// Default tokens of a reranked document (RFC 0007 §7.5: the canonical
/// text cut to 256 tokens).
pub const DEFAULT_RERANK_DOC_TOKENS: usize = 256;
/// Default tokens per reranker batch: documents are decoded in chunks of
/// about this many tokens after the shared prefix.
pub const DEFAULT_RERANK_BATCH_TOKENS: usize = 2048;
/// Version of the reranker prompt format (Qwen3-Reranker's chat prompt),
/// hashed into the reranker's model key.
pub const RERANK_PROMPT_VERSION: u32 = 1;

/// How a reranker is loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankOptions {
    /// Documents are cut to this many tokens.
    pub max_doc_tokens: usize,
    /// Document tokens per decode call (raised to fit one document).
    pub batch_tokens: usize,
    /// Worker threads; `None` uses every usable core
    /// ([`crate::budget::Cores::usable`]).
    pub threads: Option<usize>,
    /// Run on the CPU even when a GPU backend is compiled in.
    pub cpu: bool,
    /// The prompt's instruction; `None` uses the preset's.
    pub instruction: Option<String>,
}

impl Default for RerankOptions {
    fn default() -> Self {
        Self {
            max_doc_tokens: DEFAULT_RERANK_DOC_TOKENS,
            batch_tokens: DEFAULT_RERANK_BATCH_TOKENS,
            threads: None,
            cpu: false,
            instruction: None,
        }
    }
}

impl RerankOptions {
    /// The instruction in effect for a preset.
    #[must_use]
    pub fn instruction<'a>(&'a self, preset: &'a Preset) -> &'a str {
        match (&self.instruction, preset.query) {
            (Some(i), _) => i,
            (None, QueryStyle::Instruct { instruction }) => instruction,
            // A custom reranker that declares no instruction gets the
            // built-in one.
            (None, QueryStyle::Prefix { prefix: "" }) => crate::presets::RERANK_INSTRUCTION,
            (None, QueryStyle::Prefix { prefix }) => prefix,
        }
    }

    /// What a reranker's scores can be compared with: BLAKE3 (hex) of the
    /// weights' sha256, the prompt format, the instruction and the document
    /// budget.
    #[must_use]
    pub fn model_key(&self, preset: &Preset) -> String {
        let text = format!(
            "{}\n{RERANK_PROMPT_VERSION}\n{}\n{}",
            preset.weights.sha256,
            self.instruction(preset),
            self.max_doc_tokens
        );
        blake3::hash(text.as_bytes()).to_hex().to_string()
    }
}

/// Scores documents against a query (second stage, RFC 0007 §7.5).
pub trait Reranker: Send + Sync {
    /// One score per document, higher is more relevant, in document order.
    ///
    /// # Errors
    ///
    /// Runtime failures.
    fn rerank(&self, query: &str, docs: &[&str]) -> Result<Vec<f32>>;

    /// The preset, or `endpoint:<model>` for a reranker endpoint.
    fn preset(&self) -> &str;

    /// What the scores can be compared with ([`RerankOptions::model_key`]).
    fn model_key(&self) -> &str;

    /// Whether the query and the candidates' text leave this process (an
    /// endpoint or a provider).
    fn remote(&self) -> bool {
        false
    }
}

/// `preset` as a reranker.
///
/// # Errors
///
/// [`Error::Invalid`] for an entry of another role.
pub fn as_reranker(preset: &'static Preset) -> Result<&'static Preset> {
    if preset.role == Role::Reranker {
        return Ok(preset);
    }
    Err(Error::Invalid(format!(
        "preset `{}` is an {}, not a reranker; `rueca models list` shows the roles",
        preset.name,
        preset.role.as_str()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::{DEFAULT_RERANK_PRESET, RERANK_INSTRUCTION, builtin};

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| vars.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone())
    }

    /// Off by default; the environment wins over the file; a bad count is
    /// an error naming where it came from.
    #[test]
    fn settings_resolve_environment_over_file() {
        let none = RetrievalConfig::default();
        assert_eq!(RerankSettings::resolve(&none, &env_of(&[])).unwrap(), RerankSettings::default());
        assert_eq!(RerankSettings::default(), RerankSettings { on: false, k: 50, preset: None, endpoint: None });
        let file = RetrievalConfig {
            rerank: Some(true),
            rerank_k: Some(20),
            rerank_preset: Some("custom:judge".into()),
            ..RetrievalConfig::default()
        };
        let from_file = RerankSettings::resolve(&file, &env_of(&[])).unwrap();
        assert_eq!(from_file, RerankSettings { on: true, k: 20, preset: Some("custom:judge".into()), endpoint: None });
        let env = env_of(&[(RERANK_ENV, "1"), (RERANK_K_ENV, "30"), (RERANK_PRESET_ENV, "qwen3-reranker-0.6b-q8")]);
        let from_env = RerankSettings::resolve(&file, &env).unwrap();
        assert_eq!((from_env.on, from_env.k, from_env.preset.as_deref()), (true, 30, Some("qwen3-reranker-0.6b-q8")));
        // The environment turns off what the file turned on.
        assert_eq!(RerankSettings::resolve(&file, &env_of(&[(RERANK_ENV, "0")])).unwrap(), RerankSettings::default());
        // The preset variable alone does not turn the stage on, and with
        // the stage off nothing else is read: a stale or wrong variable
        // cannot change an answer.
        let url = crate::endpoint::RERANK_ENDPOINT_ENV;
        for stale in [&[(RERANK_PRESET_ENV, "x")][..], &[(RERANK_K_ENV, "0")], &[(url, "not a url")]] {
            assert_eq!(RerankSettings::resolve(&none, &env_of(stale)).unwrap(), RerankSettings::default(), "{stale:?}");
        }
        // RUECA_RERANK may name the preset, as RUECA_EMBED does.
        let named = RerankSettings::resolve(&none, &env_of(&[(RERANK_ENV, "custom:judge")])).unwrap();
        assert_eq!((named.on, named.preset.as_deref()), (true, Some("custom:judge")));
        for on in ["1", "true", "on", "yes"] {
            assert!(RerankSettings::resolve(&none, &env_of(&[(RERANK_ENV, on)])).unwrap().on, "{on}");
        }
        for bad in ["0", "201", "many"] {
            let e = RerankSettings::resolve(&none, &env_of(&[(RERANK_ENV, "1"), (RERANK_K_ENV, bad)]));
            let e = e.unwrap_err().to_string();
            assert!(e.contains("RUECA_RERANK_K") && e.contains("1..=200"), "{e}");
        }
        // An endpoint replaces the local weights; a file's preset gives
        // way to it, a preset variable next to it is a contradiction.
        let model = crate::endpoint::RERANK_ENDPOINT_MODEL_ENV;
        let served = env_of(&[(RERANK_ENV, "1"), (url, "http://gpu:8080"), (model, "bge-reranker")]);
        let s = RerankSettings::resolve(&file, &served).unwrap();
        assert_eq!(s.endpoint.as_ref().map(|e| e.model.as_str()), Some("bge-reranker"));
        let both = env_of(&[
            (RERANK_ENV, "1"),
            (url, "http://gpu:8080"),
            (model, "m"),
            (RERANK_PRESET_ENV, "qwen3-reranker-0.6b-q8"),
        ]);
        let e = RerankSettings::resolve(&none, &both).unwrap_err().to_string();
        assert!(e.contains("RUECA_RERANK_ENDPOINT is set and `qwen3-reranker-0.6b-q8` names a local reranker"), "{e}");
        let half = env_of(&[(RERANK_ENV, "1"), (url, "http://gpu:8080")]);
        let e = RerankSettings::resolve(&none, &half).unwrap_err().to_string();
        assert!(e.contains("RUECA_RERANK_ENDPOINT is set without RUECA_RERANK_ENDPOINT_MODEL"), "{e}");
        let bad_file = RetrievalConfig { rerank: Some(true), rerank_k: Some(0), ..RetrievalConfig::default() };
        let e = RerankSettings::resolve(&bad_file, &env_of(&[])).unwrap_err().to_string();
        assert!(e.contains("[retrieval] rerank_k"), "{e}");
    }

    #[test]
    fn reranker_presets_are_not_embedders() {
        let p = builtin(DEFAULT_RERANK_PRESET).unwrap();
        assert_eq!(p.role, Role::Reranker);
        assert!(as_reranker(p).is_ok());
        let err = as_reranker(builtin(crate::DEFAULT_PRESET).unwrap()).unwrap_err().to_string();
        assert!(err.contains("is an embedder, not a reranker"), "{err}");
        let o = RerankOptions::default();
        assert_eq!(o.instruction(p), RERANK_INSTRUCTION);
        let key = o.model_key(p);
        assert_eq!(key.len(), 64);
        let other = RerankOptions { instruction: Some("x".into()), ..RerankOptions::default() };
        assert_ne!(other.model_key(p), key);
        let short = RerankOptions { max_doc_tokens: 128, ..RerankOptions::default() };
        assert_ne!(short.model_key(p), key);
    }
}
