//! Provider presets (RFC 0007 §3.5, §18.6): embedders and rerankers behind
//! a provider's HTTP API, named `remote:<provider>/<model>`.
//!
//! **The exception they are.** Every other model keeps the query on the
//! local machine. A provider has no local weights, so the **query is
//! embedded by the provider too**, and a provider reranker reads the query
//! with the candidates. They are opt-in behind `allow_remote`
//! ([`crate::config::remote_gate`]), and an answer that used one says so
//! (`retrieval.remote`).
//!
//! | Provider | Embeddings | Rerank | API key |
//! |---|---|---|---|
//! | `voyage` | `POST /v1/embeddings` (`input_type`, `output_dimension`) | `POST /v1/rerank` | `VOYAGE_API_KEY` |
//! | `openai` | `POST /v1/embeddings` (`dimensions`) | — | `OPENAI_API_KEY` |
//! | `gemini` | `POST /v1beta/models/<model>:batchEmbedContents` (`taskType`, `outputDimensionality`) | — | `GEMINI_API_KEY` |
//! | `cohere` | — | `POST /v2/rerank` | `COHERE_API_KEY` |
//!
//! Any model of a provider is accepted (`remote:voyage/voyage-3.5`);
//! [`LISTED`] holds the ones RFC 0007 §3.5 compared. A base URL override
//! per provider (`RUECA_VOYAGE_BASE_URL`, `RUECA_OPENAI_BASE_URL`,
//! `RUECA_GEMINI_BASE_URL`, `RUECA_COHERE_BASE_URL`) serves proxies and
//! gateways. Amazon Bedrock is not implemented (it needs SigV4 signing).
//!
//! - **Keys.** The embed key of a provider preset hashes provider, model,
//!   API version, output width, text builder version and token budget
//!   ([`crate::EmbedKey::remote`]). A provider publishes no weights
//!   version, so one that changes weights behind a name is not detected,
//!   and there is nothing to probe against.
//! - **Batching** per provider: at most [`Provider::batch_limits`] inputs
//!   and estimated tokens (4 characters per token) per request.
//! - **Retries** on 429, 5xx and transport errors ([`crate::http`]).
//! - Every vector is L2-normalized on arrival.
//! - **Not measured.** No request was ever sent to a real provider by the
//!   project's tests or bench: the clients are checked against a local
//!   fake of each API. The tier of every provider preset is `unmeasured`.

use crate::EmbedOptions;
#[cfg(feature = "embeddings")]
use crate::InputKind;
use crate::error::{Error, Result};
use crate::key::{Backend, EmbedKey, ModelKey, ModelMeta, VectorEncoding};
use crate::presets::{Pooling, Role};

#[cfg(feature = "embeddings")]
pub use client::{Endpoint, RemoteEmbedder, RemoteReranker};

/// The prefix of every provider preset name.
pub const REMOTE_PREFIX: &str = "remote:";

/// Whether `name` is a provider preset (`remote:<provider>/<model>`).
#[must_use]
pub fn is_remote_preset(name: &str) -> bool {
    name.starts_with(REMOTE_PREFIX)
}

/// The provider presets RFC 0007 §3.5 compared: name and role. Any other
/// model of these providers works by name.
pub const LISTED: &[(&str, Role)] = &[
    ("remote:voyage/voyage-code-4", Role::Embedder),
    ("remote:voyage/voyage-code-3", Role::Embedder),
    ("remote:openai/text-embedding-3-large", Role::Embedder),
    ("remote:gemini/gemini-embedding-001", Role::Embedder),
    ("remote:voyage/rerank-2.5", Role::Reranker),
    ("remote:cohere/rerank-v3.5", Role::Reranker),
];

/// An embedding or rerank API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// Voyage AI.
    Voyage,
    /// OpenAI.
    OpenAi,
    /// Google Gemini API.
    Gemini,
    /// Cohere (rerank).
    Cohere,
}

impl Provider {
    /// The provider of a preset name's `<provider>` part.
    #[must_use]
    pub fn parse(s: &str) -> Option<Provider> {
        Some(match s {
            "voyage" => Provider::Voyage,
            "openai" => Provider::OpenAi,
            "gemini" => Provider::Gemini,
            "cohere" => Provider::Cohere,
            _ => return None,
        })
    }

    /// The name in preset names.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Voyage => "voyage",
            Provider::OpenAi => "openai",
            Provider::Gemini => "gemini",
            Provider::Cohere => "cohere",
        }
    }

    /// The environment variable holding the API key.
    #[must_use]
    pub fn key_env(self) -> &'static str {
        match self {
            Provider::Voyage => "VOYAGE_API_KEY",
            Provider::OpenAi => "OPENAI_API_KEY",
            Provider::Gemini => "GEMINI_API_KEY",
            Provider::Cohere => "COHERE_API_KEY",
        }
    }

    /// The environment variable overriding the base URL.
    #[must_use]
    pub fn base_url_env(self) -> &'static str {
        match self {
            Provider::Voyage => "RUECA_VOYAGE_BASE_URL",
            Provider::OpenAi => "RUECA_OPENAI_BASE_URL",
            Provider::Gemini => "RUECA_GEMINI_BASE_URL",
            Provider::Cohere => "RUECA_COHERE_BASE_URL",
        }
    }

    /// The public endpoint.
    #[must_use]
    pub fn default_base_url(self) -> &'static str {
        match self {
            Provider::Voyage => "https://api.voyageai.com",
            Provider::OpenAi => "https://api.openai.com",
            Provider::Gemini => "https://generativelanguage.googleapis.com",
            Provider::Cohere => "https://api.cohere.com",
        }
    }

    /// The API version in the request path, hashed into the embed key.
    #[must_use]
    pub fn api_version(self) -> &'static str {
        match self {
            Provider::Voyage | Provider::OpenAi => "v1",
            Provider::Gemini => "v1beta",
            Provider::Cohere => "v2",
        }
    }

    /// Inputs and estimated tokens per embeddings request (under the
    /// documented limits: Voyage 1,000 inputs and 120K tokens for its large
    /// models, OpenAI 2,048 inputs and 300K tokens, Gemini 100 requests per
    /// batch).
    #[must_use]
    pub fn batch_limits(self) -> (usize, usize) {
        match self {
            Provider::Voyage => (256, 100_000),
            Provider::OpenAi => (512, 250_000),
            Provider::Gemini => (100, 200_000),
            Provider::Cohere => (96, 100_000),
        }
    }
}

/// A parsed `remote:<provider>/<model>` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSpec {
    /// The full preset name.
    pub name: String,
    /// The API.
    pub provider: Provider,
    /// The provider's model id.
    pub model: String,
    /// Embedder, or reranker for `rerank*` models.
    pub role: Role,
}

impl RemoteSpec {
    /// Parses a preset name; `Ok(None)` when it is not a `remote:` name.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`]: an unknown provider, no model, or a role the
    /// provider is not implemented for (Cohere embeddings, OpenAI or
    /// Gemini rerank; Bedrock altogether).
    pub fn parse(name: &str) -> Result<Option<RemoteSpec>> {
        let Some(rest) = name.strip_prefix(REMOTE_PREFIX) else { return Ok(None) };
        let (p, model) = rest.split_once('/').unwrap_or((rest, ""));
        if p == "bedrock" {
            return Err(Error::Invalid(format!(
                "`{name}`: Amazon Bedrock is not implemented (it needs AWS SigV4 signing); a gateway that speaks \
                 the OpenAI API works as `remote:openai/<model>` with RUECA_OPENAI_BASE_URL"
            )));
        }
        let provider = Provider::parse(p).ok_or_else(|| {
            Error::Invalid(format!("unknown provider `{p}` in `{name}`: expected voyage, openai, gemini or cohere"))
        })?;
        if model.is_empty() {
            return Err(Error::Invalid(format!("`{name}` names no model: expected `remote:{p}/<model>`")));
        }
        let role = if model.starts_with("rerank") { Role::Reranker } else { Role::Embedder };
        match (provider, role) {
            (Provider::Cohere, Role::Embedder) => {
                Err(Error::Invalid(format!("`{name}`: Cohere is implemented for rerank only")))
            }
            (Provider::OpenAi | Provider::Gemini, Role::Reranker) => {
                Err(Error::Invalid(format!("`{name}`: rerank is implemented for `voyage` and `cohere`")))
            }
            _ => Ok(Some(RemoteSpec { name: name.to_string(), provider, model: model.to_string(), role })),
        }
    }

    /// The spec of a `remote:` embedder.
    ///
    /// # Errors
    ///
    /// As [`RemoteSpec::parse`]; a name that is not `remote:`, or a
    /// reranker.
    pub fn embedder(name: &str) -> Result<RemoteSpec> {
        let spec = RemoteSpec::parse(name)?
            .ok_or_else(|| Error::Invalid(format!("`{name}` is not a `remote:<provider>/<model>` preset")))?;
        if spec.role != Role::Embedder {
            return Err(Error::Invalid(format!("preset `{name}` is a reranker, not an embedder")));
        }
        Ok(spec)
    }

    /// The width the provider returns without an explicit one.
    #[must_use]
    pub fn default_dims(&self) -> usize {
        match self.provider {
            Provider::OpenAi if self.model == "text-embedding-3-large" => 3072,
            Provider::OpenAi => 1536,
            Provider::Gemini if self.model.starts_with("gemini-embedding") => 3072,
            Provider::Gemini => 768,
            _ => 1024,
        }
    }

    /// What of a caller's text goes to the provider, for the refusal and
    /// the log line.
    #[must_use]
    pub fn sends(&self) -> String {
        let api = format!("the {} API", self.provider.as_str());
        match self.role {
            Role::Embedder => format!("the text of every embedded symbol, and then every query, to {api}"),
            Role::Reranker => format!("each query and the text of its first candidates to {api}"),
        }
    }
}

/// Tokens of a text as estimated without a tokenizer (4 characters each).
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4) + 1
}

/// The audit record of a provider embedder, without any request: width
/// from `opts.dims`, else the model's default.
///
/// # Errors
///
/// A reranker spec, or a zero width.
pub fn describe(spec: &RemoteSpec, opts: &EmbedOptions) -> Result<ModelMeta> {
    if spec.role != Role::Embedder {
        return Err(Error::Invalid(format!("preset `{}` is a reranker, not an embedder", spec.name)));
    }
    let dims = opts.dims.unwrap_or_else(|| spec.default_dims());
    if dims == 0 {
        return Err(Error::Invalid(format!("--dims 0 is not a width of `{}`", spec.name)));
    }
    let p = spec.provider;
    let embed_key =
        EmbedKey::remote(p.as_str(), &spec.model, p.api_version(), dims, opts.text_builder_version, opts.max_tokens);
    let encoding = VectorEncoding::F32;
    let (_, batch_tokens) = p.batch_limits();
    Ok(ModelMeta {
        preset: spec.name.clone(),
        model: format!("{}/{}", p.as_str(), spec.model),
        model_sha256: String::new(),
        quantization: String::new(),
        dims,
        max_dims: dims,
        pooling: Pooling::Provider,
        query_prefix: String::new(),
        document_prefix: String::new(),
        token_budget: opts.max_tokens,
        query_token_budget: opts.query_max_tokens.unwrap_or(crate::DEFAULT_MAX_TOKENS),
        text_builder_version: opts.text_builder_version,
        encoding,
        embed_key,
        model_key: ModelKey::new(&embed_key, dims, encoding),
        runtime: "remote".into(),
        runtime_version: format!("{} {}", p.as_str(), p.api_version()),
        backend: Backend::Remote,
        cpu_level: String::new(),
        batch_tokens,
        ubatch_tokens: batch_tokens,
        threads: 1,
    })
}

/// What a provider calls the two kinds of input.
#[cfg(feature = "embeddings")]
fn kind_name(provider: Provider, kind: InputKind) -> &'static str {
    match (provider, kind) {
        (Provider::Gemini, InputKind::Query) => "CODE_RETRIEVAL_QUERY",
        (Provider::Gemini, InputKind::Document) => "RETRIEVAL_DOCUMENT",
        (_, InputKind::Query) => "query",
        (_, InputKind::Document) => "document",
    }
}

#[cfg(feature = "embeddings")]
mod client {
    use serde_json::{Value, json};

    use super::{Provider, RemoteSpec, describe, estimate_tokens, kind_name};
    use crate::endpoint::Backoff;
    use crate::error::{Error, Result};
    use crate::http::{Auth, Client};
    use crate::key::{ModelKey, ModelMeta};
    use crate::presets::Role;
    use crate::vector::{l2_normalize, pack_batches};
    use crate::{EmbedInput, EmbedOptions, Embedder, InputKind, Reranker};

    /// Where and how a provider is called.
    #[derive(Clone, PartialEq, Eq)]
    pub struct Endpoint {
        /// Scheme, host and optional path prefix.
        pub base_url: String,
        /// The API key.
        pub api_key: String,
        /// Retries.
        pub backoff: Backoff,
    }

    impl Endpoint {
        /// The provider's endpoint: base URL from its override variable or
        /// the public one, key from its key variable.
        ///
        /// # Errors
        ///
        /// [`Error::Invalid`] naming the key variable when it is unset.
        pub fn from_env(provider: Provider) -> Result<Endpoint> {
            let var = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
            let api_key = var(provider.key_env()).ok_or_else(|| {
                Error::Invalid(format!(
                    "a `remote:{}/…` preset needs an API key: set {}",
                    provider.as_str(),
                    provider.key_env()
                ))
            })?;
            let base_url = var(provider.base_url_env()).unwrap_or_else(|| provider.default_base_url().to_string());
            Ok(Endpoint { base_url, api_key, backoff: Backoff::default() })
        }

        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base_url.trim_end_matches('/'))
        }

        fn auth(&self, provider: Provider) -> Auth<'_> {
            match provider {
                Provider::Gemini => Auth::Header("x-goog-api-key", &self.api_key),
                _ => Auth::Bearer(&self.api_key),
            }
        }
    }

    /// An embedder behind a provider's API. Documents **and queries** go
    /// to the provider.
    pub struct RemoteEmbedder {
        spec: RemoteSpec,
        endpoint: Endpoint,
        client: Client,
        meta: ModelMeta,
    }

    impl RemoteEmbedder {
        /// An embedder of `spec` calling `endpoint`, with the width and
        /// keys of [`describe`].
        ///
        /// # Errors
        ///
        /// As [`describe`].
        pub fn new(spec: RemoteSpec, endpoint: Endpoint, opts: &EmbedOptions) -> Result<RemoteEmbedder> {
            let meta = describe(&spec, opts)?;
            let client = Client::new(format!("provider {}", spec.provider.as_str()), endpoint.backoff);
            Ok(RemoteEmbedder { spec, endpoint, client, meta })
        }

        /// The request of one batch: path and body.
        fn request(&self, kind: InputKind, texts: &[&str]) -> (String, Value) {
            let dims = self.meta.dims;
            let custom = dims != self.spec.default_dims();
            let model = self.spec.model.as_str();
            let kind = kind_name(self.spec.provider, kind);
            match self.spec.provider {
                Provider::Gemini => {
                    let requests: Vec<Value> = texts
                        .iter()
                        .map(|t| {
                            let mut r = json!({
                                "model": format!("models/{model}"),
                                "content": {"parts": [{"text": t}]},
                                "taskType": kind,
                            });
                            if custom {
                                r["outputDimensionality"] = json!(dims);
                            }
                            r
                        })
                        .collect();
                    (format!("/v1beta/models/{model}:batchEmbedContents"), json!({ "requests": requests }))
                }
                Provider::OpenAi => {
                    let mut body = json!({"model": model, "input": texts, "encoding_format": "float"});
                    if custom {
                        body["dimensions"] = json!(dims);
                    }
                    ("/v1/embeddings".into(), body)
                }
                _ => {
                    let mut body = json!({"model": model, "input": texts, "input_type": kind, "truncation": true});
                    if custom {
                        body["output_dimension"] = json!(dims);
                    }
                    ("/v1/embeddings".into(), body)
                }
            }
        }

        /// The vectors of an answer, in input order, normalized.
        fn vectors(&self, answer: &Value, n: usize) -> Result<Vec<Vec<f32>>> {
            let rows: Vec<(usize, &Value)> = match self.spec.provider {
                Provider::Gemini => answer["embeddings"]
                    .as_array()
                    .map(|a| a.iter().enumerate().map(|(i, e)| (i, &e["values"])).collect())
                    .unwrap_or_default(),
                _ => answer["data"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .enumerate()
                            .map(|(i, e)| {
                                let at = e["index"].as_u64().and_then(|x| usize::try_from(x).ok());
                                (at.unwrap_or(i), &e["embedding"])
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            };
            let mut out: Vec<Option<Vec<f32>>> = vec![None; n];
            for (i, v) in rows {
                let slot = out.get_mut(i).ok_or_else(|| self.client.error(format!("answer index {i} out of range")))?;
                *slot = Some(self.vector(v)?);
            }
            out.into_iter().map(|v| v.ok_or_else(|| self.client.error(format!("{n} inputs, fewer vectors")))).collect()
        }

        fn vector(&self, v: &Value) -> Result<Vec<f32>> {
            let a = v.as_array().ok_or_else(|| self.client.error("an embedding is not an array"))?;
            #[allow(clippy::cast_possible_truncation)]
            let mut out: Vec<f32> = a.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect();
            if out.len() != self.meta.dims {
                return Err(self.client.error(format!(
                    "returned {} dimensions, expected {} (set `dims` to the model's width)",
                    out.len(),
                    self.meta.dims
                )));
            }
            l2_normalize(&mut out);
            Ok(out)
        }

        /// Embeds texts of one kind, in batches within the provider's
        /// limits.
        fn embed_kind(&self, kind: InputKind, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            let (items, tokens) = self.spec.provider.batch_limits();
            let lens: Vec<usize> = texts.iter().map(|t| estimate_tokens(t)).collect();
            let mut out = Vec::with_capacity(texts.len());
            for r in pack_batches(&lens, tokens, items) {
                let batch = &texts[r];
                let (path, body) = self.request(kind, batch);
                let answer =
                    self.client.post(&self.endpoint.url(&path), self.endpoint.auth(self.spec.provider), &body)?;
                out.extend(self.vectors(&answer, batch.len())?);
            }
            Ok(out)
        }
    }

    impl Embedder for RemoteEmbedder {
        fn model_key(&self) -> &ModelKey {
            &self.meta.model_key
        }

        fn dims(&self) -> usize {
            self.meta.dims
        }

        fn meta(&self) -> &ModelMeta {
            &self.meta
        }

        fn token_count(&self, input: &EmbedInput) -> usize {
            estimate_tokens(&input.text).min(self.meta.input_budget(input.kind).max(1))
        }

        /// The provider cuts a text at its own limit.
        fn kept_text<'t>(&self, text: &'t str) -> &'t str {
            text
        }

        fn embed(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>> {
            let mut out: Vec<Option<Vec<f32>>> = vec![None; inputs.len()];
            for kind in [InputKind::Document, InputKind::Query] {
                let idx: Vec<usize> = (0..inputs.len()).filter(|&i| inputs[i].kind == kind).collect();
                if idx.is_empty() {
                    continue;
                }
                let texts: Vec<&str> = idx.iter().map(|&i| inputs[i].text.as_str()).collect();
                for (i, v) in idx.into_iter().zip(self.embed_kind(kind, &texts)?) {
                    out[i] = Some(v);
                }
            }
            out.into_iter().map(|v| v.ok_or_else(|| self.client.error("missing vector"))).collect()
        }
    }

    /// A reranker behind a provider's API (`voyage`, `cohere`).
    pub struct RemoteReranker {
        spec: RemoteSpec,
        endpoint: Endpoint,
        client: Client,
        key: String,
    }

    impl RemoteReranker {
        /// A reranker of `spec` calling `endpoint`.
        ///
        /// # Errors
        ///
        /// An embedder spec.
        pub fn new(spec: RemoteSpec, endpoint: Endpoint) -> Result<RemoteReranker> {
            if spec.role != Role::Reranker {
                return Err(Error::Invalid(format!("preset `{}` is an embedder, not a reranker", spec.name)));
            }
            let p = spec.provider;
            let text = format!("remote\n{}\n{}\n{}", p.as_str(), spec.model, p.api_version());
            let key = blake3::hash(text.as_bytes()).to_hex().to_string();
            let client = Client::new(format!("provider {}", p.as_str()), endpoint.backoff);
            Ok(RemoteReranker { spec, endpoint, client, key })
        }
    }

    impl Reranker for RemoteReranker {
        fn rerank(&self, query: &str, docs: &[&str]) -> Result<Vec<f32>> {
            if docs.is_empty() {
                return Ok(Vec::new());
            }
            let model = self.spec.model.as_str();
            let (path, body) = match self.spec.provider {
                Provider::Cohere => ("/v2/rerank", json!({"model": model, "query": query, "documents": docs})),
                _ => ("/v1/rerank", json!({"model": model, "query": query, "documents": docs, "truncation": true})),
            };
            let answer = self.client.post(&self.endpoint.url(path), self.endpoint.auth(self.spec.provider), &body)?;
            crate::endpoint::rerank_scores(&answer, docs.len(), &self.client)
        }

        fn preset(&self) -> &str {
            &self.spec.name
        }

        fn model_key(&self) -> &str {
            &self.key
        }

        fn remote(&self) -> bool {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names() {
        assert_eq!(RemoteSpec::parse("qwen3-0.6b-q8").unwrap(), None);
        let s = RemoteSpec::parse("remote:voyage/voyage-code-3").unwrap().unwrap();
        assert_eq!((s.provider, s.model.as_str(), s.role), (Provider::Voyage, "voyage-code-3", Role::Embedder));
        let r = RemoteSpec::parse("remote:cohere/rerank-v3.5").unwrap().unwrap();
        assert_eq!(r.role, Role::Reranker);
        for (name, needle) in [
            ("remote:bedrock/titan-embed-text-v2", "Bedrock is not implemented"),
            ("remote:cohere/embed-v4", "rerank only"),
            ("remote:openai/rerank-x", "implemented for `voyage` and `cohere`"),
            ("remote:acme/x", "unknown provider `acme`"),
            ("remote:voyage", "names no model"),
        ] {
            let e = RemoteSpec::parse(name).unwrap_err().to_string();
            assert!(e.contains(needle), "{name}: {e}");
        }
        assert!(RemoteSpec::embedder("remote:voyage/rerank-2.5").unwrap_err().to_string().contains("is a reranker"));
        assert!(RemoteSpec::embedder("qwen3-0.6b-q8").is_err());
        for (name, role) in LISTED {
            assert_eq!(RemoteSpec::parse(name).unwrap().unwrap().role, *role, "{name}");
            assert!(is_remote_preset(name));
        }
        assert!(s.sends().contains("and then every query, to the voyage API"));
    }

    #[test]
    fn keys_depend_on_provider_model_and_width() {
        let s = RemoteSpec::parse("remote:voyage/voyage-code-3").unwrap().unwrap();
        let a = describe(&s, &EmbedOptions::default()).unwrap();
        assert_eq!((a.dims, a.backend, a.pooling), (1024, Backend::Remote, Pooling::Provider));
        let b = describe(&s, &EmbedOptions { dims: Some(512), ..EmbedOptions::default() }).unwrap();
        assert_ne!(a.embed_key, b.embed_key);
        let o = RemoteSpec::parse("remote:openai/voyage-code-3").unwrap().unwrap();
        assert_ne!(
            describe(&o, &EmbedOptions { dims: Some(1024), ..EmbedOptions::default() }).unwrap().embed_key,
            a.embed_key
        );
        assert_eq!(describe(&o, &EmbedOptions::default()).unwrap().dims, 1536);
        // Never the key of a local model.
        let local = crate::presets::builtin(crate::DEFAULT_PRESET).unwrap();
        let rt = crate::RuntimeInfo { runtime: "x", version: "", backend: Backend::Cpu, threads: 1 };
        assert_ne!(crate::model_meta(local, &EmbedOptions::default(), rt).unwrap().embed_key, a.embed_key);
    }
}
