//! The presets manifest, compiled into the binary (RFC 0007 §3.1, §4.4).
//!
//! Every preset names one GGUF file by URL, sha256 and size. Official files
//! are pinned to a Hugging Face revision (the URL holds the commit), and
//! their sha256 is the Git LFS object id published for that revision.
//! Rueca's own conversions are release assets of `DevArKaDiA/rueca-models`,
//! one immutable tag per file.
//! Weights are never in the binary: [`crate::ModelCache`] downloads them only
//! on request (`rueca models pull`) and checks them against this table.
//!
//! The table holds the Qwen3-Embedding family (RFC 0007 §3.1; the default is
//! the owner's decision recorded in `docs/decisions.md`) and the encoder
//! presets of RFC 0007 §18.5, which enter as `measured` options and are
//! never the default. Another model is one more [`Preset`] entry: weights
//! file, pooling, query style and widths. A deployer's own model is not in
//! this table: [`crate::registry`] adds it from the environment.

use serde::Serialize;

use crate::error::{Error, Result};

/// Default query instruction for code retrieval: the issue-shaped one, chosen
/// by the phase 0 sweep on the S1 calibration split (RFC 0007 §5.3; mean
/// objective 68.5 against 66.7 for [`QUESTION_INSTRUCTION`] and 68.0 for a
/// code-search instruction; recorded in `docs/decisions.md`). Documents carry
/// no instruction, so changing it invalidates no stored vector (§5.4).
pub const DEFAULT_CODE_INSTRUCTION: &str =
    "Given a GitHub issue, retrieve the source code functions that must change to fix it";

/// The question-shaped instruction the phase 0 sweep started from.
pub const QUESTION_INSTRUCTION: &str =
    "Given a natural-language question about a codebase, retrieve the code symbols that answer it";

/// Qwen's own code-retrieval instruction (Qwen3-Embedding `task_prompts.json`),
/// a phase 0 sweep candidate.
pub const QWEN_CODE_INSTRUCTION: &str =
    "Given a question about coding, retrieval code or passage that can solve user's question";

/// The issue-localization instruction of RFC 0007 §5.3, a phase 0 sweep
/// candidate.
pub const ISSUE_INSTRUCTION: &str = "Given a GitHub issue or a question about a code base, retrieve the functions, \
     classes or sections that answer it or must change";

/// Whether a preset can be used, and when it could be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetStatus {
    /// Weights downloadable now.
    Available,
    /// A file whose download is not published yet; a local file with the
    /// pinned sha256 still loads.
    Unavailable,
}

impl PresetStatus {
    /// The manifest spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
        }
    }
}

/// What a catalogue entry does (RFC 0007 §18.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Turns texts into vectors.
    Embedder,
    /// Scores (query, document) pairs ([`crate::Reranker`], RFC 0007
    /// §7.5). Choosing one as the embedder is an error.
    Reranker,
}

impl Role {
    /// The manifest spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Embedder => "embedder",
            Self::Reranker => "reranker",
        }
    }
}

/// How much the project knows about an entry's quality (RFC 0007 §18.5).
/// A tier is information, never a gate: only [`Tier::Default`] has floors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// The default preset, gated by RFC 0007 §11.2.
    Default,
    /// Bench rows are published (`docs/decisions.md`).
    Measured,
    /// No published rows: a custom entry, or a preset nobody measured.
    Unmeasured,
}

impl Tier {
    /// The manifest spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Measured => "measured",
            Self::Unmeasured => "unmeasured",
        }
    }
}

/// How token states become one vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Pooling {
    /// The last token's state (decoder embedders, Qwen3).
    Last,
    /// The first token's state (BERT-family encoders).
    Cls,
    /// The mean over tokens.
    Mean,
    /// Whatever a provider's API does (`remote:` presets): not a pooling
    /// a local file can declare.
    Provider,
}

impl Pooling {
    /// Stable name, hashed into the embed key.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Last => "last",
            Self::Cls => "cls",
            Self::Mean => "mean",
            Self::Provider => "provider",
        }
    }

    /// Parses `last`, `cls` or `mean` (case-insensitive).
    #[must_use]
    pub fn parse(value: &str) -> Option<Pooling> {
        match value.trim().to_ascii_lowercase().as_str() {
            "last" => Some(Self::Last),
            "cls" => Some(Self::Cls),
            "mean" => Some(Self::Mean),
            _ => None,
        }
    }
}

/// How a query is turned into model input. Documents get
/// [`Preset::document_prefix`], which is empty for every preset in this
/// manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "style", rename_all = "snake_case")]
pub enum QueryStyle {
    /// Qwen3: `Instruct: {instruction}\nQuery:{query}` (model card format,
    /// no space after `Query:`).
    Instruct {
        /// The default instruction; [`crate::EmbedOptions::query_instruction`]
        /// overrides it.
        instruction: &'static str,
    },
    /// A fixed prefix before the query (encoder models).
    Prefix {
        /// The prefix.
        prefix: &'static str,
    },
}

/// One weights file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WeightsFile {
    /// File name inside `<models>/<preset>/`.
    pub file_name: &'static str,
    /// Download URL (pinned revision).
    pub url: &'static str,
    /// Lower-case hex sha256 of the file.
    pub sha256: &'static str,
    /// Size in bytes; 0 when a custom entry does not declare it.
    pub bytes: u64,
    /// A custom model used in place (RFC 0007 §18.5): the file's path. It
    /// is never copied into the cache nor downloaded.
    pub local: Option<&'static str>,
}

/// One manifest entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Preset {
    /// Preset name (`qwen3-0.6b-q8`).
    pub name: &'static str,
    /// Upstream model.
    pub model: &'static str,
    /// Upstream repository revision the weights come from.
    pub revision: &'static str,
    /// Model license (SPDX).
    pub license: &'static str,
    /// Embedder or reranker.
    pub role: Role,
    /// What the project measured of it.
    pub tier: Tier,
    /// CPU tokens per second measured on the reference machine
    /// (`docs/decisions.md`, 2026-12-31: an Apple M4 Pro, 9 threads,
    /// `rueca embed --bench --cpu`); `None` when not measured. A rough
    /// guide to the cost of a cold index, not a promise.
    pub cpu_tokens_per_s: Option<u32>,
    /// Availability.
    pub status: PresetStatus,
    /// Weights quantization (`Q8_0`, `F16`, `Q4_K_M`).
    pub quantization: &'static str,
    /// Full output width.
    pub dims: usize,
    /// Smallest Matryoshka width the model was trained for.
    pub min_dims: usize,
    /// Model context length in tokens.
    pub context: usize,
    /// Pooling.
    pub pooling: Pooling,
    /// Query formatting.
    pub query: QueryStyle,
    /// Prefix of every document (empty for every built-in preset), keyed
    /// in the embed key.
    pub document_prefix: &'static str,
    /// The weights file.
    pub weights: WeightsFile,
    /// One line for `rueca models list`.
    pub note: &'static str,
}

const QWEN_INSTRUCT: QueryStyle = QueryStyle::Instruct { instruction: DEFAULT_CODE_INSTRUCTION };

/// Download URL of a file of an official Qwen GGUF repository, pinned to the
/// revision recorded in [`qwen`].
macro_rules! qwen_url {
    (B06, $file:literal) => {
        concat!(
            "https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/",
            $file
        )
    };
    (B4, $file:literal) => {
        concat!(
            "https://huggingface.co/Qwen/Qwen3-Embedding-4B-GGUF/resolve/f4602530db1d980e16da9d7d3a70294cf5c190be/",
            $file
        )
    };
    (B8, $file:literal) => {
        concat!(
            "https://huggingface.co/Qwen/Qwen3-Embedding-8B-GGUF/resolve/69d0e58a13e463cd99a9b83e3f5fee7c10265fab/",
            $file
        )
    };
}

impl Preset {
    /// The weights, if `rueca models pull` can download them now.
    ///
    /// # Errors
    ///
    /// [`Error::Unavailable`] for a file whose download is not published.
    pub fn pullable(&self) -> Result<&WeightsFile> {
        match self.status {
            PresetStatus::Available => Ok(&self.weights),
            PresetStatus::Unavailable => Err(Error::Unavailable {
                preset: self.name.to_string(),
                status: self.status.as_str().to_string(),
                reason: self.note.to_string(),
            }),
        }
    }
}

/// A Qwen3-Embedding preset with an official GGUF file.
const fn qwen(
    name: &'static str,
    size: Qwen,
    quantization: &'static str,
    (tier, cpu_tokens_per_s): (Tier, Option<u32>),
    weights: WeightsFile,
    note: &'static str,
) -> Preset {
    let (model, revision, dims) = match size {
        Qwen::B06 => ("Qwen/Qwen3-Embedding-0.6B-GGUF", "370f27d7550e0def9b39c1f16d3fbaa13aa67728", 1024),
        Qwen::B4 => ("Qwen/Qwen3-Embedding-4B-GGUF", "f4602530db1d980e16da9d7d3a70294cf5c190be", 2560),
        Qwen::B8 => ("Qwen/Qwen3-Embedding-8B-GGUF", "69d0e58a13e463cd99a9b83e3f5fee7c10265fab", 4096),
    };
    Preset {
        name,
        model,
        revision,
        license: "Apache-2.0",
        role: Role::Embedder,
        tier,
        cpu_tokens_per_s,
        status: PresetStatus::Available,
        quantization,
        dims,
        min_dims: 32,
        context: 32_768,
        pooling: Pooling::Last,
        query: QWEN_INSTRUCT,
        document_prefix: "",
        weights,
        note,
    }
}

#[derive(Clone, Copy)]
enum Qwen {
    B06,
    B4,
    B8,
}

/// An encoder model (BERT family) the manifest has presets of.
#[derive(Clone, Copy)]
struct Encoder {
    model: &'static str,
    revision: &'static str,
    license: &'static str,
    dims: usize,
    context: usize,
    pooling: Pooling,
    query: QueryStyle,
}

/// The query prefix of CodeRankEmbed (its model card); documents get none.
pub const CODERANK_QUERY_PREFIX: &str = "Represent this query for searching relevant code: ";

/// `nomic-ai/CodeRankEmbed`: NomicBERT, 137M parameters, trained for code
/// retrieval.
const CODERANK: Encoder = Encoder {
    model: "nomic-ai/CodeRankEmbed",
    revision: "3c4b60807d71f79b43f3c4363786d9493691f8b1",
    license: "MIT",
    dims: 768,
    context: 8192,
    pooling: Pooling::Cls,
    query: QueryStyle::Prefix { prefix: CODERANK_QUERY_PREFIX },
};

/// `ibm-granite/granite-embedding-small-english-r2`: ModernBERT, 47M
/// parameters, general English retrieval with code in its training mix.
const GRANITE_SMALL: Encoder = Encoder {
    model: "ibm-granite/granite-embedding-small-english-r2",
    revision: "2ab6fa8ea2d674564defd37171ae19079b864b33",
    license: "Apache-2.0",
    dims: 384,
    context: 8192,
    pooling: Pooling::Cls,
    query: QueryStyle::Prefix { prefix: "" },
};

/// `sentence-transformers/all-MiniLM-L6-v2`: BERT, 22M parameters, the
/// fastest entry; 512 positions (its card cuts at 256).
const MINILM_L6: Encoder = Encoder {
    model: "sentence-transformers/all-MiniLM-L6-v2",
    revision: "1110a243fdf4706b3f48f1d95db1a4f5529b4d41",
    license: "Apache-2.0",
    dims: 384,
    context: 512,
    pooling: Pooling::Mean,
    query: QueryStyle::Prefix { prefix: "" },
};

/// `jinaai/jina-embeddings-v2-base-code`: JinaBERT, 161M parameters, 30
/// programming languages, mean pooling, no prefix.
const JINA_V2_CODE: Encoder = Encoder {
    model: "jinaai/jina-embeddings-v2-base-code",
    revision: "516f4baf13dec4ddddda8631e019b5737c8bc250",
    license: "Apache-2.0",
    dims: 768,
    context: 8192,
    pooling: Pooling::Mean,
    query: QueryStyle::Prefix { prefix: "" },
};

/// An encoder preset. Its width is fixed (no Matryoshka training).
const fn encoder(
    name: &'static str,
    upstream: Encoder,
    quantization: &'static str,
    (status, cpu_tokens_per_s): (PresetStatus, Option<u32>),
    weights: WeightsFile,
    note: &'static str,
) -> Preset {
    Preset {
        name,
        model: upstream.model,
        revision: upstream.revision,
        license: upstream.license,
        role: Role::Embedder,
        tier: Tier::Measured,
        cpu_tokens_per_s,
        status,
        quantization,
        dims: upstream.dims,
        min_dims: upstream.dims,
        context: upstream.context,
        pooling: upstream.pooling,
        query: upstream.query,
        document_prefix: "",
        weights,
        note,
    }
}

/// Where a Rueca conversion is published: a release asset of
/// `DevArKaDiA/rueca-models`, under a tag that never changes its file (a new
/// conversion is a new tag). A conversion enters the table `unavailable`
/// until its release exists.
macro_rules! conversion_url {
    ($tag:literal, $file:literal) => {
        concat!("https://github.com/DevArKaDiA/rueca-models/releases/download/", $tag, "/", $file)
    };
}

const CONVERSION_NOTE: &str = "Rueca conversion (convert_hf_to_gguf.py at llama.cpp d81235049384), \
     published in DevArKaDiA/rueca-models";

/// The instruction of the reranker prompt for code (Qwen3-Reranker's
/// `<Instruct>:` line). Pinned apart from the embedder's: the phase 0
/// instruction sweep measured embedders only, so the reranker keeps the
/// question-shaped text (RFC 0007 §7.5).
pub const RERANK_INSTRUCTION: &str = QUESTION_INSTRUCTION;

/// The reranker used when `RUECA_RERANK_PRESET` names none: the first
/// one of the catalogue (RFC 0007 §18.5). Rerankers are off by default.
pub const DEFAULT_RERANK_PRESET: &str = "qwen3-reranker-0.6b-q8";

/// A Qwen3-Reranker preset (RFC 0007 §7.5): a causal LM converted with
/// llama.cpp's `convert_hf_to_gguf.py`, which turns the `yes` / `no` rows
/// of the LM head into a two-way classifier (`cls.output`, rank pooling).
const fn qwen_reranker(
    name: &'static str,
    (model, revision): (&'static str, &'static str),
    quantization: &'static str,
    (status, tier): (PresetStatus, Tier),
    dims: usize,
    weights: WeightsFile,
    note: &'static str,
) -> Preset {
    Preset {
        name,
        model,
        revision,
        license: "Apache-2.0",
        role: Role::Reranker,
        tier,
        cpu_tokens_per_s: None,
        status,
        quantization,
        dims,
        min_dims: dims,
        context: 32_768,
        pooling: Pooling::Last,
        query: QueryStyle::Instruct { instruction: RERANK_INSTRUCTION },
        document_prefix: "",
        weights,
        note,
    }
}

/// The default preset: the owner's decision (RFC 0007 §3.3, `docs/decisions.md`).
pub const DEFAULT_PRESET: &str = "qwen3-0.6b-q8";

/// Every preset, default first.
pub static PRESETS: &[Preset] = &[
    qwen(
        "qwen3-0.6b-q8",
        Qwen::B06,
        "Q8_0",
        (Tier::Default, Some(1_450)),
        WeightsFile {
            file_name: "Qwen3-Embedding-0.6B-Q8_0.gguf",
            url: qwen_url!(B06, "Qwen3-Embedding-0.6B-Q8_0.gguf"),
            sha256: "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
            bytes: 639_150_592,
            local: None,
        },
        "default (docs/decisions.md); official Q8_0",
    ),
    qwen(
        "qwen3-0.6b-f16",
        Qwen::B06,
        "F16",
        (Tier::Unmeasured, None),
        WeightsFile {
            file_name: "Qwen3-Embedding-0.6B-f16.gguf",
            url: qwen_url!(B06, "Qwen3-Embedding-0.6B-f16.gguf"),
            sha256: "421a27e58d165478cc7acb984a688c2aa41404968b0203e7cd743ece44c54340",
            bytes: 1_197_629_632,
            local: None,
        },
        "reference for rank overlap; official f16",
    ),
    qwen(
        "qwen3-4b-q4",
        Qwen::B4,
        "Q4_K_M",
        (Tier::Unmeasured, None),
        WeightsFile {
            file_name: "Qwen3-Embedding-4B-Q4_K_M.gguf",
            url: qwen_url!(B4, "Qwen3-Embedding-4B-Q4_K_M.gguf"),
            sha256: "2b0cf8f17b4c723c27303015383c27ec4bf2d8314bb677d05e920dd70bb0f16b",
            bytes: 2_496_703_776,
            local: None,
        },
        "official Q4_K_M; slow on a CPU, an accelerator is advised",
    ),
    qwen(
        "qwen3-4b-q8",
        Qwen::B4,
        "Q8_0",
        (Tier::Unmeasured, None),
        WeightsFile {
            file_name: "Qwen3-Embedding-4B-Q8_0.gguf",
            url: qwen_url!(B4, "Qwen3-Embedding-4B-Q8_0.gguf"),
            sha256: "b60ae5ce2dd6a0b77f82cadf21def1f310a3e10cde380ad0081b07a9d416949d",
            bytes: 4_279_660_224,
            local: None,
        },
        "official Q8_0; slow on a CPU, an accelerator is advised",
    ),
    qwen(
        "qwen3-8b-q4",
        Qwen::B8,
        "Q4_K_M",
        (Tier::Unmeasured, None),
        WeightsFile {
            file_name: "Qwen3-Embedding-8B-Q4_K_M.gguf",
            url: qwen_url!(B8, "Qwen3-Embedding-8B-Q4_K_M.gguf"),
            sha256: "3fcd3febec8b3fd64435204db75bf0dd73b91e8d0661e0331acfe7e7c3120b85",
            bytes: 4_676_804_928,
            local: None,
        },
        "official Q4_K_M; slow on a CPU, an accelerator is advised",
    ),
    qwen(
        "qwen3-8b-q8",
        Qwen::B8,
        "Q8_0",
        (Tier::Unmeasured, None),
        WeightsFile {
            file_name: "Qwen3-Embedding-8B-Q8_0.gguf",
            url: qwen_url!(B8, "Qwen3-Embedding-8B-Q8_0.gguf"),
            sha256: "d20ddc71e8a5c4344f2343481e242233a997dc5eaff442427a945836c97b4deb",
            bytes: 8_047_105_824,
            local: None,
        },
        "official Q8_0; slow on a CPU, an accelerator is advised",
    ),
    encoder(
        "coderank-137m",
        CODERANK,
        "F16",
        (PresetStatus::Available, Some(5_838)),
        WeightsFile {
            file_name: "CodeRankEmbed-F16.gguf",
            url: conversion_url!("coderankembed-f16-v1", "CodeRankEmbed-F16.gguf"),
            sha256: "8017b5bca09c111b5264cd686274b361aa54213a10cdf307eced3a3a0940444c",
            bytes: 274_181_632,
            local: None,
        },
        CONVERSION_NOTE,
    ),
    encoder(
        "coderank-137m-q8",
        CODERANK,
        "Q8_0",
        (PresetStatus::Available, Some(8_456)),
        WeightsFile {
            file_name: "CodeRankEmbed-Q8_0.gguf",
            url: conversion_url!("coderankembed-q8_0-v1", "CodeRankEmbed-Q8_0.gguf"),
            sha256: "829cc983d0c54aec5705ee6a3cdf12f6f87db145300d88ec2145bc235d94be9a",
            bytes: 146_033_152,
            local: None,
        },
        CONVERSION_NOTE,
    ),
    encoder(
        "granite-small-47m",
        GRANITE_SMALL,
        "F16",
        (PresetStatus::Available, Some(15_964)),
        WeightsFile {
            file_name: "granite-embedding-small-english-r2-F16.gguf",
            url: conversion_url!(
                "granite-embedding-small-english-r2-f16-v1",
                "granite-embedding-small-english-r2-F16.gguf"
            ),
            sha256: "1b258a4a54d7dfacefae85277220b5704402364550037b8b318a050d4168b2b5",
            bytes: 97_119_808,
            local: None,
        },
        CONVERSION_NOTE,
    ),
    encoder(
        "minilm-l6-22m",
        MINILM_L6,
        "F16",
        (PresetStatus::Available, Some(34_657)),
        WeightsFile {
            file_name: "all-MiniLM-L6-v2-F16.gguf",
            url: conversion_url!("all-minilm-l6-v2-f16-v1", "all-MiniLM-L6-v2-F16.gguf"),
            sha256: "eead83d0c33bb7bd48988ba924046f501413723e0877077212c4edf86a12e26d",
            bytes: 46_226_848,
            local: None,
        },
        CONVERSION_NOTE,
    ),
    encoder(
        "jina-v2-base-code-161m",
        JINA_V2_CODE,
        "Q8_0",
        (PresetStatus::Available, Some(7_901)),
        WeightsFile {
            file_name: "jina-embeddings-v2-base-code-q8_0.gguf",
            url: "https://huggingface.co/ggml-org/jina-embeddings-v2-base-code-Q8_0-GGUF/resolve/05e79e9a6c8b99491e92ebb28d753268f8601e3c/jina-embeddings-v2-base-code-q8_0.gguf",
            sha256: "3bd1722f09350209aa3ada93df55882666c58194bfbbbe81c30545d731cb4e7a",
            bytes: 172_869_280,
            local: None,
        },
        "Q8_0 published by ggml-org (the llama.cpp organization)",
    ),
    qwen_reranker(
        "qwen3-reranker-0.6b-q8",
        ("Qwen/Qwen3-Reranker-0.6B", "e61197ed45024b0ed8a2d74b80b4d909f1255473"),
        "Q8_0",
        (PresetStatus::Unavailable, Tier::Measured),
        1024,
        WeightsFile {
            file_name: "Qwen3-Reranker-0.6B-Q8_0.gguf",
            url: conversion_url!("qwen3-reranker-0.6b-q8_0-v1", "Qwen3-Reranker-0.6B-Q8_0.gguf"),
            sha256: "def2f55d8729597c9456a441f9cc7781bbbbc1ac5ce8592a404a7575e30dd81e",
            bytes: 639_153_376,
            local: None,
        },
        "reranker, off by default (RUECA_RERANK); Rueca conversion (convert_hf_to_gguf.py --outtype q8_0 at \
         llama.cpp d81235049384) that is not published yet: convert it (docs/how-it-works.md §10, Rerankers) \
         and register the file with `rueca models import qwen3-reranker-0.6b-q8 <file>`",
    ),
];

/// Finds a preset by name: a built-in one, or a custom model of the
/// process's catalogue ([`crate::registry::catalogue`]).
///
/// # Errors
///
/// [`Error::UnknownPreset`] when no entry has that name, or what made the
/// custom entries unusable (`RUECA_EMBED_MODEL`, `RUECA_MODELS_FILE`).
pub fn preset(name: &str) -> Result<&'static Preset> {
    crate::registry::catalogue()?.get(name)
}

/// Finds a built-in preset by name.
///
/// # Errors
///
/// [`Error::UnknownPreset`].
pub fn builtin(name: &str) -> Result<&'static Preset> {
    PRESETS.iter().find(|p| p.name == name).ok_or_else(|| Error::UnknownPreset {
        name: name.to_string(),
        known: PRESETS.iter().map(|p| p.name).collect::<Vec<_>>().join(", "),
        hint: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn manifest_integrity() {
        let mut names = HashSet::new();
        let mut files = HashSet::new();
        for p in PRESETS {
            assert!(names.insert(p.name), "duplicate preset {}", p.name);
            assert!(!p.name.contains(':') && !p.name.contains('/'), "{}", p.name);
            assert!(p.min_dims <= p.dims, "{}", p.name);
            let w = p.weights;
            assert_eq!(w.sha256.len(), 64, "{}", p.name);
            assert!(w.sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{}", p.name);
            assert!(w.bytes > 0, "{}", p.name);
            assert!(w.url.starts_with("https://") && w.url.ends_with(w.file_name), "{}", p.name);
            if w.url.starts_with("https://huggingface.co/Qwen/") {
                assert!(w.url.contains(p.revision), "{}: the URL pins the revision", p.name);
            }
            assert!(w.local.is_none(), "{}", p.name);
            assert_eq!(p.role == Role::Reranker, p.name.contains("rerank"), "{}", p.name);
            assert_eq!(p.tier == Tier::Default, p.name == DEFAULT_PRESET, "{}", p.name);
            assert!(files.insert(w.sha256), "duplicate file in {}", p.name);
            assert_eq!(p.status == PresetStatus::Available, p.pullable().is_ok(), "{}", p.name);
        }
        assert_eq!(PRESETS[0].name, DEFAULT_PRESET);
        assert!(preset("nope").is_err());
    }

    /// The encoder conversions are published (`DevArKaDiA/rueca-models`,
    /// one release per tag): each preset pulls the exact release asset,
    /// with the sha256 and size of the file Rueca made.
    #[test]
    fn conversions_are_published_in_rueca_models() {
        let published = [
            (
                "coderank-137m",
                "coderankembed-f16-v1/CodeRankEmbed-F16.gguf",
                "8017b5bca09c111b5264cd686274b361aa54213a10cdf307eced3a3a0940444c",
                274_181_632,
            ),
            (
                "coderank-137m-q8",
                "coderankembed-q8_0-v1/CodeRankEmbed-Q8_0.gguf",
                "829cc983d0c54aec5705ee6a3cdf12f6f87db145300d88ec2145bc235d94be9a",
                146_033_152,
            ),
            (
                "granite-small-47m",
                "granite-embedding-small-english-r2-f16-v1/granite-embedding-small-english-r2-F16.gguf",
                "1b258a4a54d7dfacefae85277220b5704402364550037b8b318a050d4168b2b5",
                97_119_808,
            ),
            (
                "minilm-l6-22m",
                "all-minilm-l6-v2-f16-v1/all-MiniLM-L6-v2-F16.gguf",
                "eead83d0c33bb7bd48988ba924046f501413723e0877077212c4edf86a12e26d",
                46_226_848,
            ),
        ];
        for (name, asset, sha256, bytes) in published {
            let p = builtin(name).unwrap();
            assert_eq!(p.status, PresetStatus::Available, "{name}");
            let w = p.pullable().unwrap();
            assert_eq!(
                w.url,
                format!("https://github.com/DevArKaDiA/rueca-models/releases/download/{asset}"),
                "{name}"
            );
            assert_eq!((w.sha256, w.bytes), (sha256, bytes), "{name}");
        }
        let conversions = PRESETS
            .iter()
            .filter(|p| p.status == PresetStatus::Available && p.weights.url.contains("/DevArKaDiA/rueca-models/"))
            .count();
        assert_eq!(conversions, published.len(), "every published conversion is listed here");
        // The reranker's conversion is pinned and not published: its file
        // loads once imported, and `pull` says why it cannot download it.
        let r = builtin(DEFAULT_RERANK_PRESET).unwrap();
        assert_eq!((r.role, r.status), (Role::Reranker, PresetStatus::Unavailable));
        assert!(r.pullable().unwrap_err().to_string().contains("rueca models import"));
    }

    /// A preset whose download is not published refuses `pull` and says why.
    #[test]
    fn an_unavailable_preset_is_not_pullable() {
        let mut p = *builtin("minilm-l6-22m").unwrap();
        p.status = PresetStatus::Unavailable;
        let err = p.pullable().unwrap_err().to_string();
        assert!(err.contains("`minilm-l6-22m` is unavailable"), "{err}");
    }

    #[test]
    fn default_preset_is_the_official_q8() {
        let p = preset(DEFAULT_PRESET).unwrap();
        let w = p.weights;
        assert_eq!(w.sha256, "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439");
        assert_eq!(w.bytes, 639_150_592);
        assert_eq!((p.dims, p.pooling, p.status), (1024, Pooling::Last, PresetStatus::Available));
        assert!(matches!(p.query, QueryStyle::Instruct { instruction } if instruction == DEFAULT_CODE_INSTRUCTION));
    }
}
