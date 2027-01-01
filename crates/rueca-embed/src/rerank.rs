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

use crate::error::{Error, Result};
use crate::presets::{Preset, QueryStyle, Role};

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
