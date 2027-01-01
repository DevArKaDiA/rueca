//! Endpoints (RFC 0007 §18.6): a server the deployer runs, in place of the
//! local runtime.
//!
//! **Accelerator endpoint** (`RUECA_EMBED_ENDPOINT`, `_MODEL`, `_KEY`): an
//! OpenAI-compatible server (`POST /v1/embeddings`: llama-server, TEI,
//! vLLM) that holds the weights of a catalogue model. [`EndpointEmbedder`]
//! sends it the **documents** of bulk indexing; queries are embedded by
//! the local file, on the CPU. The vectors take the preset's embed key, so
//! they mix with the ones the local runtime computes, and the audit record
//! says `backend: "endpoint"`.
//!
//! - **The probe.** Before anything is embedded, a fixed set of texts
//!   ([`probe_texts`]) is embedded both ways, and the endpoint is refused
//!   unless the mean cosine is at least [`PROBE_MIN_COSINE`]: a server
//!   with other weights, another pooling or a missing end-of-text token
//!   fails it. A server that answers another width fails before that.
//! - **The token budget.** The local tokenizer decides what a document's
//!   budget keeps ([`crate::Embedder::kept_text`]), and only that prefix of
//!   the text is sent: the server never sees more than the local runtime
//!   would embed.
//!
//! **Reranker endpoint** (`RUECA_RERANK_ENDPOINT`, `_MODEL`, `_KEY`): a
//! Cohere-shaped rerank API (`POST /v1/rerank` with `model`, `query`,
//! `documents`, `top_n`; llama-server and vLLM serve it). There are no
//! local weights to compare with, so it has no probe, and the query goes
//! to the server with the candidates.
//!
//! Both send code out of the process, so both need `allow_remote`
//! ([`crate::config::remote_gate`]); this module only talks HTTP.

//!
//! The configuration ([`EndpointConfig`]) is in every build; the clients
//! need the `embeddings` feature, which brings the HTTP stack.

use std::time::Duration;

use crate::error::{Error, Result};
use crate::key::{Backend, ModelMeta};

#[cfg(feature = "embeddings")]
pub(crate) use client::rerank_scores;
#[cfg(feature = "embeddings")]
pub use client::{EndpointEmbedder, EndpointReranker};

/// Retries of a request on 429, 5xx and transport errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// Attempts in all (the first included).
    pub attempts: u32,
    /// Wait before the first retry; doubled after each.
    pub base: Duration,
    /// Longest wait (also caps `Retry-After`).
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Backoff { attempts: 5, base: Duration::from_millis(500), max: Duration::from_secs(30) }
    }
}

/// Base URL of the accelerator endpoint.
pub const EMBED_ENDPOINT_ENV: &str = "RUECA_EMBED_ENDPOINT";
/// The model name the accelerator endpoint expects.
pub const EMBED_ENDPOINT_MODEL_ENV: &str = "RUECA_EMBED_ENDPOINT_MODEL";
/// Bearer token of the accelerator endpoint, optional.
pub const EMBED_ENDPOINT_KEY_ENV: &str = "RUECA_EMBED_ENDPOINT_KEY";
/// Base URL of the reranker endpoint.
pub const RERANK_ENDPOINT_ENV: &str = "RUECA_RERANK_ENDPOINT";
/// The model name the reranker endpoint expects.
pub const RERANK_ENDPOINT_MODEL_ENV: &str = "RUECA_RERANK_ENDPOINT_MODEL";
/// Bearer token of the reranker endpoint, optional.
pub const RERANK_ENDPOINT_KEY_ENV: &str = "RUECA_RERANK_ENDPOINT_KEY";

/// The mean cosine the probe needs (RFC 0007 §18.6).
pub const PROBE_MIN_COSINE: f32 = 0.99;

/// A server and the model it is asked for.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointConfig {
    /// Base URL (`http://gpu-box:8080`); a trailing `/v1` is accepted.
    pub url: String,
    /// The model name the server expects.
    pub model: String,
    /// Bearer token.
    pub key: Option<String>,
    /// Retries.
    pub backoff: Backoff,
}

impl std::fmt::Debug for EndpointConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token never reaches a log.
        f.debug_struct("EndpointConfig")
            .field("url", &self.origin())
            .field("model", &self.model)
            .field("key", &self.key.as_ref().map(|_| "…"))
            .finish_non_exhaustive()
    }
}

impl EndpointConfig {
    /// The endpoint the variables `url_env`, `<url_env>_MODEL` and
    /// `<url_env>_KEY` declare through `get`, if any.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] naming the variable: a URL that is not `http://`
    /// or `https://`, a URL without a model name, a model or key without a
    /// URL.
    pub fn resolve(get: &dyn Fn(&str) -> Option<String>, url_env: &str) -> Result<Option<EndpointConfig>> {
        let var = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let (model_env, key_env) = (format!("{url_env}_MODEL"), format!("{url_env}_KEY"));
        let Some(url) = var(url_env) else {
            if let Some(k) = [&model_env, &key_env].into_iter().find(|k| var(k).is_some()) {
                return Err(Error::Invalid(format!("{k} is set without {url_env}: it describes that endpoint")));
            }
            return Ok(None);
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(Error::Invalid(format!("{url_env} = `{url}`: expected an http:// or https:// URL")));
        }
        let model = var(&model_env).ok_or_else(|| {
            Error::Invalid(format!("{url_env} is set without {model_env}: name the model the server expects"))
        })?;
        Ok(Some(EndpointConfig { url, model, key: var(&key_env), backoff: Backoff::default() }))
    }

    /// The accelerator endpoint of the process environment.
    ///
    /// # Errors
    ///
    /// As [`EndpointConfig::resolve`].
    pub fn embed_from_env() -> Result<Option<EndpointConfig>> {
        EndpointConfig::resolve(&|k| std::env::var(k).ok(), EMBED_ENDPOINT_ENV)
    }

    /// The reranker endpoint of the process environment.
    ///
    /// # Errors
    ///
    /// As [`EndpointConfig::resolve`].
    pub fn rerank_from_env() -> Result<Option<EndpointConfig>> {
        EndpointConfig::resolve(&|k| std::env::var(k).ok(), RERANK_ENDPOINT_ENV)
    }

    /// Scheme, host and port: what records and messages show of the URL
    /// (a path, a query string or credentials in it are left out).
    #[must_use]
    pub fn origin(&self) -> String {
        let (scheme, rest) = self.url.split_once("://").unwrap_or(("http", &self.url));
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        format!("{scheme}://{host}")
    }

    /// The URL of `route` (`embeddings`, `rerank`) under `/v1`: a base URL
    /// that already ends in `/v1`, or in the route itself, is not extended
    /// twice.
    #[must_use]
    pub fn route(&self, route: &str) -> String {
        let base = self.url.trim_end_matches('/');
        if base.ends_with(&format!("/{route}")) {
            base.to_string()
        } else if base.ends_with("/v1") {
            format!("{base}/{route}")
        } else {
            format!("{base}/v1/{route}")
        }
    }
}

/// The texts of the probe: code in several languages, prose, a short
/// input, and one longer than any token budget (so the cut is compared
/// too). Fixed: the probe of a model is the same on every machine.
#[must_use]
pub fn probe_texts() -> Vec<String> {
    let mut long = String::from("rust Function store::compact\npath: src/store/compact.rs\n");
    for i in 0..400 {
        long.push_str(&format!("let segment_{i} = merge(&segments[{i}], &tombstones, level + {i})?;\n"));
    }
    vec![
        "python Function billing.invoice.total\npath: billing/invoice.py\ndef total(lines, tax_rate):\n    \
         \"\"\"Sum of the lines with tax.\"\"\"\n    return sum(l.amount for l in lines) * (1 + tax_rate)"
            .into(),
        "rust Method Cache::get\npath: src/cache.rs\npub fn get(&self, key: &Key) -> Option<Arc<Value>>\n\
         /// Returns the cached value and marks it as recently used.\nlet mut inner = self.inner.lock();"
            .into(),
        "typescript Function renderInvoice\npath: web/src/invoice.tsx\nexport function renderInvoice(props: \
         InvoiceProps): JSX.Element\nreturn <Table rows={props.lines.map(toRow)} />;"
            .into(),
        "go Function Retry\npath: internal/net/retry.go\nfunc Retry(ctx context.Context, attempts int, fn func() \
         error) error\n// Retry calls fn until it succeeds, with exponential backoff."
            .into(),
        "markdown Section Installation > From source\npath: README.md\nInstall the Rust toolchain and CMake, then \
         run cargo install. The first build compiles the embedding runtime and takes a few minutes."
            .into(),
        "sql Function refresh_daily_totals\npath: db/jobs.sql\nCREATE FUNCTION refresh_daily_totals() RETURNS void\n\
         INSERT INTO daily_totals SELECT day, sum(amount) FROM payments GROUP BY day;"
            .into(),
        "ok".into(),
        long,
    ]
}

/// The audit record of `local` embedded through an endpoint: the same
/// keys, `backend: "endpoint"`.
#[must_use]
pub fn endpoint_meta(mut local: ModelMeta, cfg: &EndpointConfig) -> ModelMeta {
    local.backend = Backend::Endpoint;
    local.runtime = "endpoint".into();
    local.runtime_version = format!("{} at {}", cfg.model, cfg.origin());
    local.threads = 1;
    local
}

#[cfg(feature = "embeddings")]
mod client {
    use serde_json::{Value, json};

    use super::{EndpointConfig, PROBE_MIN_COSINE, endpoint_meta, probe_texts};
    use crate::error::{Error, Result};
    use crate::http::{Auth, Client};
    use crate::key::{ModelKey, ModelMeta};
    use crate::vector::{cosine, pack_batches, truncate_normalized};
    use crate::{EmbedInput, Embedder, InputKind, Reranker};

    /// Documents per embeddings request.
    const BATCH_ITEMS: usize = 64;
    /// Tokens per embeddings request, as the local tokenizer counts them.
    const BATCH_TOKENS: usize = 16_384;

    impl EndpointConfig {
        fn auth(&self) -> Auth<'_> {
            self.key.as_deref().map_or(Auth::None, Auth::Bearer)
        }
    }

    /// An embedder whose documents are embedded by an endpoint and whose
    /// queries stay on the local model (see the module docs).
    pub struct EndpointEmbedder {
        local: Box<dyn Embedder>,
        client: Client,
        cfg: EndpointConfig,
        meta: ModelMeta,
    }

    impl EndpointEmbedder {
        /// `local` with its documents sent to `cfg`, once the probe passed.
        ///
        /// # Errors
        ///
        /// [`Error::Remote`] when the server cannot be reached or answers
        /// something else than embeddings of the model's width;
        /// [`Error::Probe`] when it serves other weights.
        pub fn connect(local: Box<dyn Embedder>, cfg: EndpointConfig) -> Result<EndpointEmbedder> {
            let meta = endpoint_meta(local.meta().clone(), &cfg);
            let client = Client::new(format!("endpoint {} (model `{}`)", cfg.origin(), cfg.model), cfg.backoff);
            let e = EndpointEmbedder { local, client, cfg, meta };
            e.probe()?;
            Ok(e)
        }

        /// Embeds [`probe_texts`] both ways and returns their mean cosine.
        ///
        /// # Errors
        ///
        /// [`Error::Probe`] below [`PROBE_MIN_COSINE`]; request failures.
        pub fn probe(&self) -> Result<f32> {
            let texts = probe_texts();
            let inputs: Vec<EmbedInput> = texts.iter().map(EmbedInput::document).collect();
            let ours = self.local.embed(&inputs)?;
            let theirs = self.embed_remote(&inputs)?;
            #[allow(clippy::cast_precision_loss)]
            let mean = ours.iter().zip(&theirs).map(|(a, b)| cosine(a, b)).sum::<f32>() / texts.len() as f32;
            tracing::info!(endpoint = %self.cfg.origin(), model = %self.cfg.model, cosine = mean, "endpoint probe");
            if mean.is_nan() || mean < PROBE_MIN_COSINE {
                return Err(Error::Probe {
                    endpoint: self.cfg.origin(),
                    model: self.cfg.model.clone(),
                    preset: self.meta.preset.clone(),
                    cosine: mean,
                    min: PROBE_MIN_COSINE,
                    texts: texts.len(),
                });
            }
            Ok(mean)
        }

        /// The documents' vectors from the endpoint, in input order, cut to
        /// the stored width and normalized.
        fn embed_remote(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>> {
            let prefix = &self.meta.document_prefix;
            let texts: Vec<String> =
                inputs.iter().map(|i| format!("{prefix}{}", self.local.kept_text(&i.text))).collect();
            let lens: Vec<usize> = inputs.iter().map(|i| self.local.token_count(i)).collect();
            let url = self.cfg.route("embeddings");
            let mut out = Vec::with_capacity(texts.len());
            for r in pack_batches(&lens, BATCH_TOKENS, BATCH_ITEMS) {
                let batch = &texts[r];
                let body = json!({"model": self.cfg.model, "input": batch, "encoding_format": "float"});
                let answer = self.client.post(&url, self.cfg.auth(), &body)?;
                out.extend(self.vectors(&answer, batch.len())?);
            }
            Ok(out)
        }

        /// The vectors of an answer (`data[].embedding`, by `index`).
        fn vectors(&self, answer: &Value, n: usize) -> Result<Vec<Vec<f32>>> {
            let rows = answer["data"].as_array().ok_or_else(|| self.client.error("the answer has no `data`"))?;
            let mut out: Vec<Option<Vec<f32>>> = vec![None; n];
            for (i, row) in rows.iter().enumerate() {
                let i = row["index"].as_u64().map_or(i, |x| usize::try_from(x).unwrap_or(usize::MAX));
                let slot = out.get_mut(i).ok_or_else(|| self.client.error(format!("answer index {i} out of range")))?;
                let values =
                    row["embedding"].as_array().ok_or_else(|| self.client.error("an embedding is not an array"))?;
                #[allow(clippy::cast_possible_truncation)]
                let v: Vec<f32> = values.iter().map(|x| x.as_f64().unwrap_or(0.0) as f32).collect();
                if v.len() != self.meta.max_dims {
                    return Err(self.client.error(format!(
                        "returned {} dimensions, `{}` has {}: the server runs another model",
                        v.len(),
                        self.meta.preset,
                        self.meta.max_dims
                    )));
                }
                *slot = Some(truncate_normalized(&v, self.meta.dims));
            }
            out.into_iter().map(|v| v.ok_or_else(|| self.client.error(format!("{n} inputs, fewer vectors")))).collect()
        }
    }

    impl Embedder for EndpointEmbedder {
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
            self.local.token_count(input)
        }

        fn embed(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>> {
            let (mut docs, mut queries) = (Vec::new(), Vec::new());
            for (i, input) in inputs.iter().enumerate() {
                match input.kind {
                    InputKind::Document => docs.push(i),
                    InputKind::Query => queries.push(i),
                }
            }
            let pick = |idx: &[usize]| idx.iter().map(|&i| inputs[i].clone()).collect::<Vec<_>>();
            let mut out: Vec<Vec<f32>> = vec![Vec::new(); inputs.len()];
            if !docs.is_empty() {
                for (i, v) in docs.iter().zip(self.embed_remote(&pick(&docs))?) {
                    out[*i] = v;
                }
            }
            // Queries never leave the machine (RFC 0007 §18.6).
            if !queries.is_empty() {
                for (i, v) in queries.iter().zip(self.local.embed(&pick(&queries))?) {
                    out[*i] = v;
                }
            }
            Ok(out)
        }
    }

    /// A reranker behind a Cohere-shaped rerank API (see the module docs).
    pub struct EndpointReranker {
        client: Client,
        cfg: EndpointConfig,
        name: String,
        key: String,
    }

    impl EndpointReranker {
        /// A reranker calling `cfg`. Nothing is requested until the first
        /// query.
        #[must_use]
        pub fn new(cfg: EndpointConfig) -> EndpointReranker {
            let name = format!("endpoint:{}", cfg.model);
            let key =
                blake3::hash(format!("endpoint\n{}\n{}", cfg.origin(), cfg.model).as_bytes()).to_hex().to_string();
            let client =
                Client::new(format!("reranker endpoint {} (model `{}`)", cfg.origin(), cfg.model), cfg.backoff);
            EndpointReranker { client, cfg, name, key }
        }
    }

    /// The scores of a rerank answer in document order: `results` (Cohere,
    /// Jina, llama-server, vLLM) or `data` (Voyage) rows of `index` and
    /// `relevance_score`, or a bare array of `index` and `score`.
    pub(crate) fn rerank_scores(answer: &Value, n: usize, client: &Client) -> Result<Vec<f32>> {
        let rows = answer
            .as_array()
            .or_else(|| answer["results"].as_array())
            .or_else(|| answer["data"].as_array())
            .ok_or_else(|| client.error("the answer has no `results`"))?;
        let mut out: Vec<Option<f32>> = vec![None; n];
        for r in rows {
            let i = r["index"].as_u64().and_then(|i| usize::try_from(i).ok());
            #[allow(clippy::cast_possible_truncation)]
            let score = r["relevance_score"].as_f64().or_else(|| r["score"].as_f64()).map(|x| x as f32);
            if let (Some(slot), Some(s)) = (i.and_then(|i| out.get_mut(i)), score) {
                *slot = Some(s);
            }
        }
        out.into_iter().map(|s| s.ok_or_else(|| client.error("a document has no score"))).collect()
    }

    impl Reranker for EndpointReranker {
        fn rerank(&self, query: &str, docs: &[&str]) -> Result<Vec<f32>> {
            if docs.is_empty() {
                return Ok(Vec::new());
            }
            let body = json!({"model": self.cfg.model, "query": query, "documents": docs, "top_n": docs.len()});
            let answer = self.client.post(&self.cfg.route("rerank"), self.cfg.auth(), &body)?;
            rerank_scores(&answer, docs.len(), &self.client)
        }

        fn preset(&self) -> &str {
            &self.name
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

    fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| vars.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone())
    }

    #[test]
    fn the_variables_declare_an_endpoint_or_name_what_is_missing() {
        let e = EMBED_ENDPOINT_ENV;
        assert_eq!(EndpointConfig::resolve(&env_of(&[]), e).unwrap(), None);
        let ok = env_of(&[
            (e, " http://gpu:8080/ "),
            (EMBED_ENDPOINT_MODEL_ENV, "qwen3"),
            (EMBED_ENDPOINT_KEY_ENV, "secret"),
        ]);
        let cfg = EndpointConfig::resolve(&ok, e).unwrap().unwrap();
        assert_eq!(
            (cfg.url.as_str(), cfg.model.as_str(), cfg.key.as_deref()),
            ("http://gpu:8080/", "qwen3", Some("secret"))
        );
        assert!(!format!("{cfg:?}").contains("secret"));
        for (vars, needle) in [
            (vec![(e, "http://gpu:8080")], "RUECA_EMBED_ENDPOINT is set without RUECA_EMBED_ENDPOINT_MODEL"),
            (vec![(EMBED_ENDPOINT_MODEL_ENV, "m")], "RUECA_EMBED_ENDPOINT_MODEL is set without RUECA_EMBED_ENDPOINT"),
            (vec![(EMBED_ENDPOINT_KEY_ENV, "k")], "RUECA_EMBED_ENDPOINT_KEY is set without RUECA_EMBED_ENDPOINT"),
            (vec![(e, "gpu:8080"), (EMBED_ENDPOINT_MODEL_ENV, "m")], "expected an http:// or https:// URL"),
        ] {
            let err = EndpointConfig::resolve(&env_of(&vars), e).unwrap_err().to_string();
            assert!(err.contains(needle), "{err}");
        }
        let r = env_of(&[(RERANK_ENDPOINT_ENV, "https://rerank.example"), (RERANK_ENDPOINT_MODEL_ENV, "bge")]);
        assert_eq!(EndpointConfig::resolve(&r, RERANK_ENDPOINT_ENV).unwrap().unwrap().model, "bge");
    }

    #[test]
    fn routes_and_origin() {
        let cfg =
            |url: &str| EndpointConfig { url: url.into(), model: "m".into(), key: None, backoff: Backoff::default() };
        assert_eq!(cfg("http://h:1").route("embeddings"), "http://h:1/v1/embeddings");
        assert_eq!(cfg("http://h:1/").route("embeddings"), "http://h:1/v1/embeddings");
        assert_eq!(cfg("http://h:1/v1").route("rerank"), "http://h:1/v1/rerank");
        assert_eq!(cfg("http://h:1/api/v1/embeddings").route("embeddings"), "http://h:1/api/v1/embeddings");
        assert_eq!(cfg("https://user:pw@h:1/x?token=1").origin(), "https://h:1");
        assert_eq!(cfg("http://h").origin(), "http://h");
    }

    #[test]
    fn the_probe_texts_are_fixed_and_include_a_long_one() {
        let t = probe_texts();
        assert_eq!(t.len(), 8);
        assert_eq!(t, probe_texts());
        assert!(t.iter().any(|x| x.len() > 512 * 8), "one text exceeds every token budget");
        assert!(t.iter().any(|x| x.len() < 8));
    }
}
