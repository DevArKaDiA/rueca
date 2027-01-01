//! llama.cpp backend through `llama-cpp-2` (RFC 0007 §4).
//!
//! One model per process; each [`Embedder::embed`] call creates a context
//! (embeddings on, the preset's pooling, unified KV cache, micro-batch equal
//! to the batch so every input fits one micro-batch), fills batches in
//! [`batch_order`] and returns the vectors in input order. Contexts are
//! created under a lock: llama.cpp may mutate the model while creating one.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::token::LlamaToken;
use llama_cpp_2::{LogOptions, send_logs_to_tracing};

use crate::error::{Error, Result};
use crate::key::{Backend, ModelKey, ModelMeta};
use crate::presets::{Pooling, Preset};
use crate::vector::{batch_order, pack_batches, restore_order, truncate_normalized};
use crate::{EmbedInput, EmbedOptions, Embedder, InputKind, RuntimeInfo, model_input};

/// Runtime family recorded in [`ModelMeta`].
pub const RUNTIME: &str = "llama.cpp";
/// Binding crate version and the llama.cpp commit it vendors.
pub const RUNTIME_VERSION: &str = "llama-cpp-2 0.1.161 (llama.cpp 0.6.0, d81235049384)";

/// Sequences per batch (llama.cpp's `LLAMA_MAX_SEQ`).
pub(super) const MAX_SEQS: usize = 256;
/// Layers offloaded on a GPU backend: all of them.
pub(super) const ALL_LAYERS: u32 = 999;

static BACKEND: OnceLock<std::result::Result<LlamaBackend, String>> = OnceLock::new();

/// The process-wide llama.cpp backend, initialized once, logging through
/// `tracing` (visible with `-v`).
pub(super) fn backend() -> Result<&'static LlamaBackend> {
    let b = BACKEND.get_or_init(|| {
        send_logs_to_tracing(LogOptions::default());
        LlamaBackend::init().map_err(|e| e.to_string())
    });
    b.as_ref().map_err(|e| Error::Runtime(e.clone()))
}

pub(super) fn runtime<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> Error + '_ {
    move |e| Error::Runtime(format!("{what}: {e}"))
}

/// A GGUF embedding model loaded with llama.cpp.
#[derive(Debug)]
pub struct LlamaEmbedder {
    model: LlamaModel,
    meta: ModelMeta,
    query_prefix: String,
    document_prefix: &'static str,
    pooling: LlamaPoolingType,
    bos: Option<LlamaToken>,
    eos: Option<LlamaToken>,
    gpu: bool,
    lock: Mutex<()>,
}

/// The llama.cpp pooling of a preset.
fn pooling_type(pooling: Pooling) -> LlamaPoolingType {
    match pooling {
        Pooling::Last => LlamaPoolingType::Last,
        Pooling::Cls => LlamaPoolingType::Cls,
        Pooling::Mean => LlamaPoolingType::Mean,
        // No local preset has it; the file's own pooling would apply.
        Pooling::Provider => LlamaPoolingType::Unspecified,
    }
}

impl LlamaEmbedder {
    /// Loads `weights` (already verified against `preset`).
    ///
    /// # Errors
    ///
    /// Invalid options, a model that is not a pooled embedder of the
    /// preset's width, a GPU backend that was asked for by name and does
    /// not initialize, runtime failures.
    pub fn load(preset: &'static Preset, weights: &Path, opts: EmbedOptions) -> Result<Self> {
        opts.output_dims(preset)?;
        let backend = backend()?;
        let gpu = use_gpu(&opts, backend)?;
        let layers = if gpu { ALL_LAYERS } else { 0 };
        let params = LlamaModelParams::default().with_n_gpu_layers(layers);
        let model = LlamaModel::load_from_file(backend, weights, &params).map_err(runtime("cannot load model"))?;
        let width = usize::try_from(model.n_embd()).unwrap_or(0);
        if width != preset.dims {
            return Err(Error::Runtime(format!(
                "`{}`: the model's embedding width is {width}, its catalogue entry says {}",
                preset.name, preset.dims
            )));
        }
        let vocab = model.vocab();
        let bos = vocab.should_add_bos().then(|| vocab.bos());
        let eos = vocab.should_add_eos().then(|| vocab.eos());
        let meta = build_meta(preset, &opts, gpu)?;
        let query_prefix = opts.query_prefix(preset);
        Ok(Self {
            model,
            meta,
            query_prefix,
            document_prefix: preset.document_prefix,
            pooling: pooling_type(preset.pooling),
            bos,
            eos,
            gpu,
            lock: Mutex::new(()),
        })
    }

    fn text_of(&self, input: &EmbedInput) -> String {
        model_input(input, &self.query_prefix, self.document_prefix)
    }

    /// Tokenizes without special tokens, cuts to the budget of `kind`
    /// (documents: the keyed token budget; queries: their own), then adds the
    /// model's BOS / EOS (Qwen3 appends `<|endoftext|>`, which its
    /// last-token pooling reads; BERT encoders wrap the text in `[CLS]` …
    /// `[SEP]`).
    fn tokens(&self, text: &str, kind: InputKind) -> Vec<LlamaToken> {
        let mut body = self.model.vocab().tokenize(text.as_bytes(), false, false);
        let specials = usize::from(self.bos.is_some()) + usize::from(self.eos.is_some());
        body.truncate(self.meta.input_budget(kind).saturating_sub(specials));
        let mut out = Vec::with_capacity(body.len() + specials);
        out.extend(self.bos);
        out.extend(body);
        out.extend(self.eos);
        out
    }

    fn context(&self) -> Result<LlamaContext<'_>> {
        let n = u32::try_from(self.meta.batch_tokens).map_err(runtime("batch size"))?;
        let threads = i32::try_from(self.meta.threads).unwrap_or(i32::MAX);
        let params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(n))
            .with_n_batch(n)
            .with_n_ubatch(n)
            .with_n_seq_max(MAX_SEQS as u32)
            .with_kv_unified(true)
            .with_embeddings(true)
            .with_pooling_type(self.pooling)
            .with_n_threads(threads)
            .with_n_threads_batch(threads)
            .with_offload_kqv(self.gpu)
            .with_op_offload(self.gpu);
        self.model.new_context(backend()?, params).map_err(runtime("cannot create context"))
    }

    /// Decodes one batch of sequences and reads one pooled vector each.
    fn run_batch(
        &self,
        ctx: &mut LlamaContext<'_>,
        batch: &mut LlamaBatch<'_>,
        seqs: &[&[LlamaToken]],
    ) -> Result<Vec<Vec<f32>>> {
        batch.clear();
        for (seq, toks) in seqs.iter().enumerate() {
            let id = i32::try_from(seq).map_err(runtime("sequence id"))?;
            batch.add_sequence(toks, id, true).map_err(runtime("batch"))?;
        }
        ctx.clear_kv_cache();
        ctx.decode(batch).map_err(runtime("decode"))?;
        (0..seqs.len())
            .map(|seq| {
                let id = i32::try_from(seq).map_err(runtime("sequence id"))?;
                let pooled = ctx.embeddings_seq_ith(id).map_err(runtime("embeddings"))?;
                Ok(truncate_normalized(pooled, self.meta.dims))
            })
            .collect()
    }
}

impl Embedder for LlamaEmbedder {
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
        self.tokens(&self.text_of(input), input.kind).len()
    }

    /// Exact when the kept tokens spell a prefix of the text (BPE
    /// vocabularies); else the default search (WordPiece lower-cases).
    fn kept_text<'t>(&self, text: &'t str) -> &'t str {
        let full = format!("{}{text}", self.document_prefix);
        let tokens = self.model.vocab().tokenize(full.as_bytes(), false, false);
        let specials = usize::from(self.bos.is_some()) + usize::from(self.eos.is_some());
        let keep = self.meta.token_budget.saturating_sub(specials);
        if tokens.len() <= keep {
            return text;
        }
        let spelled = self.model.vocab().detokenize(&tokens[..keep], false, false);
        let skip = self.document_prefix.len();
        if full.as_bytes().starts_with(&spelled) && spelled.len() >= skip {
            let mut end = spelled.len() - skip;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            return &text[..end];
        }
        let budget = self.meta.token_budget;
        crate::shortest_prefix(text, |prefix| self.token_count(&EmbedInput::document(prefix)) >= budget)
    }

    fn embed(&self, inputs: &[EmbedInput]) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let texts: Vec<String> = inputs.iter().map(|i| self.text_of(i)).collect();
        let tokens: Vec<Vec<LlamaToken>> = texts.iter().zip(inputs).map(|(t, i)| self.tokens(t, i.kind)).collect();
        let lens: Vec<usize> = tokens.iter().map(Vec::len).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let order = batch_order(&refs, &lens);
        let sorted_lens: Vec<usize> = order.iter().map(|&i| lens[i]).collect();
        let _guard = self.lock.lock().map_err(|_| Error::Runtime("embedder lock poisoned".into()))?;
        let mut ctx = self.context()?;
        let mut batch = LlamaBatch::new(self.meta.batch_tokens, MAX_SEQS as i32);
        let mut out = Vec::with_capacity(inputs.len());
        for range in pack_batches(&sorted_lens, self.meta.batch_tokens, MAX_SEQS) {
            let seqs: Vec<&[LlamaToken]> = order[range].iter().map(|&i| tokens[i].as_slice()).collect();
            out.extend(self.run_batch(&mut ctx, &mut batch, &seqs)?);
        }
        Ok(restore_order(out, &order))
    }
}

fn build_meta(preset: &Preset, opts: &EmbedOptions, gpu: bool) -> Result<ModelMeta> {
    let threads = opts.threads.unwrap_or_else(default_threads);
    crate::model_meta(
        preset,
        opts,
        RuntimeInfo { runtime: RUNTIME, version: RUNTIME_VERSION, backend: backend_kind(gpu), threads },
    )
}

/// The audit record of `preset` with `opts` on this machine, without
/// loading the weights (`rueca embed --info`, the indexer's cache lookup).
///
/// # Errors
///
/// Invalid options or a backend that does not initialize.
pub fn describe(preset: &Preset, opts: &EmbedOptions) -> Result<ModelMeta> {
    let gpu = use_gpu(opts, backend()?)?;
    build_meta(preset, opts, gpu)
}

/// Whether the model is offloaded: never with `cpu`, else when llama.cpp
/// found a device.
///
/// # Errors
///
/// A GPU backend was asked for by name and none initialized.
fn use_gpu(opts: &EmbedOptions, backend: &LlamaBackend) -> Result<bool> {
    let gpu = !opts.cpu && backend.supports_gpu_offload();
    if opts.require_gpu && !gpu {
        return Err(Error::Runtime(format!(
            "{} asks for a GPU backend, but llama.cpp found no device to offload to; \
             use `auto` to fall back to the CPU",
            crate::budget::BACKEND_ENV
        )));
    }
    Ok(gpu)
}

pub(super) fn backend_kind(gpu: bool) -> Backend {
    if gpu { crate::budget::built_gpu().unwrap_or(Backend::Metal) } else { Backend::Cpu }
}

/// Every usable core ([`crate::budget::Cores::usable`]): performance
/// cores on Apple silicon, where the efficiency cores slow a CPU run down
/// (measured in phase 0: 10 threads 1,254 tokens/s, 14 threads 500 on an M4
/// Pro), physical cores elsewhere, and never more than the affinity mask
/// or the container's CPU quota allow. Callers that embed in bulk pass
/// their own count, with a reserve (RFC 0007 §18.3).
pub(super) fn default_threads() -> usize {
    crate::budget::Cores::detect().usable()
}
