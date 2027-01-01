//! Runtimes behind [`crate::Embedder`].
//!
//! - `llama`: llama.cpp through `llama-cpp-2` (feature `embeddings`), the
//!   primary runtime (RFC 0007 §4.2).
//! - `rerank`: Qwen3-Reranker on the same runtime (RFC 0007 §7.5).
//!
//! The `fastembed` (candle) fallback was measured in phase 0 and not kept;
//! see `docs/how-it-works.md`, "Embeddings".

#[cfg(feature = "embeddings")]
pub mod llama;
#[cfg(feature = "embeddings")]
pub mod rerank;

use std::path::Path;

use crate::error::Result;
use crate::{EmbedOptions, Embedder, ModelCache, ModelMeta, Preset, RerankOptions, Reranker};

/// Loads the preset's embedder from the cache with the default runtime.
///
/// # Errors
///
/// Missing or mismatched weights (the message names `rueca models pull`),
/// invalid options, runtime failures, or [`crate::Error::NoRuntime`] in a
/// build without the `embeddings` feature.
pub fn load(cache: &ModelCache, preset: &'static Preset, opts: &EmbedOptions) -> Result<Box<dyn Embedder>> {
    let weights = cache.resolve(preset)?;
    load_file(preset, &weights, opts)
}

#[cfg(feature = "embeddings")]
fn load_file(preset: &'static Preset, weights: &Path, opts: &EmbedOptions) -> Result<Box<dyn Embedder>> {
    Ok(Box::new(llama::LlamaEmbedder::load(preset, weights, opts.clone())?))
}

#[cfg(not(feature = "embeddings"))]
fn load_file(_preset: &'static Preset, _weights: &Path, _opts: &EmbedOptions) -> Result<Box<dyn Embedder>> {
    Err(crate::Error::NoRuntime)
}

/// The audit record (keys, dimensions, backend) of `preset` with `opts`,
/// without loading or even locating the weights (`rueca embed --info`; a
/// vector-cache lookup can use it, so a fully cached run never loads a
/// model).
///
/// # Errors
///
/// Invalid options.
pub fn describe(preset: &'static Preset, opts: &EmbedOptions) -> Result<ModelMeta> {
    describe_impl(preset, opts)
}

#[cfg(feature = "embeddings")]
fn describe_impl(preset: &'static Preset, opts: &EmbedOptions) -> Result<ModelMeta> {
    llama::describe(preset, opts)
}

#[cfg(not(feature = "embeddings"))]
fn describe_impl(preset: &'static Preset, opts: &EmbedOptions) -> Result<ModelMeta> {
    let threads = opts.threads.unwrap_or(1);
    crate::model_meta(
        preset,
        opts,
        crate::RuntimeInfo { runtime: "none", version: "", backend: crate::Backend::Cpu, threads },
    )
}

/// Loads the preset's reranker from the cache with the default runtime.
///
/// # Errors
///
/// An entry that is not a reranker, missing or mismatched weights (the
/// message names `rueca models pull` and `RUECA_MODEL_DIR`), a file
/// without a classifier head, runtime failures, or
/// [`crate::Error::NoRuntime`] in a build without the `embeddings` feature.
pub fn load_reranker(cache: &ModelCache, preset: &'static Preset, opts: &RerankOptions) -> Result<Box<dyn Reranker>> {
    let preset = crate::rerank::as_reranker(preset)?;
    let weights = cache.resolve(preset)?;
    load_reranker_file(preset, &weights, opts)
}

#[cfg(feature = "embeddings")]
fn load_reranker_file(preset: &'static Preset, weights: &Path, opts: &RerankOptions) -> Result<Box<dyn Reranker>> {
    Ok(Box::new(rerank::LlamaReranker::load(preset, weights, opts)?))
}

#[cfg(not(feature = "embeddings"))]
fn load_reranker_file(_preset: &'static Preset, _weights: &Path, _opts: &RerankOptions) -> Result<Box<dyn Reranker>> {
    Err(crate::Error::NoRuntime)
}

/// `local` with its documents embedded by the endpoint `cfg`, once the
/// probe passed (RFC 0007 §18.6).
///
/// # Errors
///
/// A server that cannot be reached or serves other weights
/// ([`crate::Error::Probe`]); [`crate::Error::NoRuntime`] in a build
/// without the `embeddings` feature.
pub fn through_endpoint(local: Box<dyn Embedder>, cfg: crate::EndpointConfig) -> Result<Box<dyn Embedder>> {
    through_endpoint_impl(local, cfg)
}

#[cfg(feature = "embeddings")]
fn through_endpoint_impl(local: Box<dyn Embedder>, cfg: crate::EndpointConfig) -> Result<Box<dyn Embedder>> {
    Ok(Box::new(crate::endpoint::EndpointEmbedder::connect(local, cfg)?))
}

#[cfg(not(feature = "embeddings"))]
fn through_endpoint_impl(_local: Box<dyn Embedder>, _cfg: crate::EndpointConfig) -> Result<Box<dyn Embedder>> {
    Err(crate::Error::NoRuntime)
}

/// The reranker behind the endpoint `cfg`.
///
/// # Errors
///
/// [`crate::Error::NoRuntime`] in a build without the `embeddings` feature.
pub fn endpoint_reranker(cfg: crate::EndpointConfig) -> Result<Box<dyn Reranker>> {
    endpoint_reranker_impl(cfg)
}

#[cfg(feature = "embeddings")]
fn endpoint_reranker_impl(cfg: crate::EndpointConfig) -> Result<Box<dyn Reranker>> {
    Ok(Box::new(crate::endpoint::EndpointReranker::new(cfg)))
}

#[cfg(not(feature = "embeddings"))]
fn endpoint_reranker_impl(_cfg: crate::EndpointConfig) -> Result<Box<dyn Reranker>> {
    Err(crate::Error::NoRuntime)
}

/// The audit record of any embedder name, without loading anything or
/// calling anyone: a catalogue entry ([`describe`]) or a `remote:`
/// provider preset.
///
/// # Errors
///
/// As [`describe`]; an unknown or invalid name.
pub fn describe_named(name: &str, opts: &EmbedOptions) -> Result<ModelMeta> {
    if crate::is_remote_preset(name) {
        return crate::provider::describe(&crate::provider::RemoteSpec::embedder(name)?, opts);
    }
    describe(crate::catalogue()?.embedder(name)?, opts)
}

/// Whether the model of any embedder name is at hand: the weights of a
/// catalogue entry, the API key of a provider preset.
///
/// # Errors
///
/// Missing or mismatched weights; a missing API key.
pub fn check_named(cache: &ModelCache, name: &str) -> Result<()> {
    if crate::is_remote_preset(name) {
        return remote_embedder(name, None).map(|_| ());
    }
    cache.resolve(crate::catalogue()?.embedder(name)?).map(|_| ())
}

/// The embedder of any name ([`load`], or a provider preset with its API
/// key from the environment). The caller has passed `allow_remote`
/// ([`crate::remote_gate`]) for a provider preset.
///
/// # Errors
///
/// As [`load`]; for a provider preset, a missing API key.
pub fn load_named(cache: &ModelCache, name: &str, opts: &EmbedOptions) -> Result<Box<dyn Embedder>> {
    if crate::is_remote_preset(name) {
        return remote_embedder(name, Some(opts))?.ok_or(crate::Error::NoRuntime);
    }
    load(cache, crate::catalogue()?.embedder(name)?, opts)
}

/// The provider embedder of `name`; `None` options only check that it
/// could be made.
#[cfg(feature = "embeddings")]
fn remote_embedder(name: &str, opts: Option<&EmbedOptions>) -> Result<Option<Box<dyn Embedder>>> {
    let spec = crate::provider::RemoteSpec::embedder(name)?;
    let endpoint = crate::provider::Endpoint::from_env(spec.provider)?;
    let Some(opts) = opts else { return Ok(None) };
    Ok(Some(Box::new(crate::provider::RemoteEmbedder::new(spec, endpoint, opts)?)))
}

#[cfg(not(feature = "embeddings"))]
fn remote_embedder(name: &str, _opts: Option<&EmbedOptions>) -> Result<Option<Box<dyn Embedder>>> {
    crate::provider::RemoteSpec::embedder(name)?;
    Err(crate::Error::NoRuntime)
}

/// The provider reranker of a `remote:` name, its API key from the
/// environment. The caller has passed `allow_remote`.
///
/// # Errors
///
/// An invalid name, an embedder, a missing API key.
pub fn remote_reranker(name: &str) -> Result<Box<dyn Reranker>> {
    remote_reranker_impl(name)
}

#[cfg(feature = "embeddings")]
fn remote_reranker_impl(name: &str) -> Result<Box<dyn Reranker>> {
    let spec = crate::provider::RemoteSpec::parse(name)?
        .ok_or_else(|| crate::Error::Invalid(format!("`{name}` is not a `remote:<provider>/<model>` preset")))?;
    let endpoint = crate::provider::Endpoint::from_env(spec.provider)?;
    Ok(Box::new(crate::provider::RemoteReranker::new(spec, endpoint)?))
}

#[cfg(not(feature = "embeddings"))]
fn remote_reranker_impl(_name: &str) -> Result<Box<dyn Reranker>> {
    Err(crate::Error::NoRuntime)
}
