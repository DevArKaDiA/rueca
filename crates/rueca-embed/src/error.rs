//! The crate's error type.

use std::path::PathBuf;

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong while resolving a preset, managing weights
/// or embedding.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The preset name is not in the catalogue.
    #[error("unknown preset `{name}`; the presets are: {known}{hint}")]
    UnknownPreset {
        /// The name asked for.
        name: String,
        /// Every usable name, comma-separated.
        known: String,
        /// What else to say (how a custom model is declared), or empty.
        hint: String,
    },
    /// The preset exists but cannot be used by this build yet.
    #[error("preset `{preset}` is {status}: {reason}")]
    Unavailable {
        /// Preset name.
        preset: String,
        /// Its manifest status (`unavailable`).
        status: String,
        /// Why, and what to use instead.
        reason: String,
    },
    /// The weights are not in the cache.
    #[error(
        "weights for preset `{preset}` are missing at {}; run `rueca models pull {preset}` \
         (downloads {url}) or set RUECA_MODEL_DIR to a directory that holds them",
        path.display()
    )]
    WeightsMissing {
        /// Preset name.
        preset: String,
        /// Where the file was expected.
        path: PathBuf,
        /// Where `rueca models pull` downloads it from.
        url: String,
    },
    /// A file's sha256 differs from the manifest.
    #[error("sha256 mismatch for {}: expected {expected}, got {actual}", path.display())]
    Sha256Mismatch {
        /// The file.
        path: PathBuf,
        /// Pinned in the manifest.
        expected: String,
        /// Computed.
        actual: String,
    },
    /// A download failed.
    #[error("download of {url} failed: {message}")]
    Download {
        /// The URL.
        url: String,
        /// What happened.
        message: String,
    },
    /// A filesystem operation failed.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// The embedding runtime failed (model load, context, decode).
    #[error("embedding runtime: {0}")]
    Runtime(String),
    /// An argument is out of range or inconsistent.
    #[error("invalid argument: {0}")]
    Invalid(String),
    /// An endpoint or a provider failed, or answered something unusable.
    #[error("{target}: {message}")]
    Remote {
        /// Which server.
        target: String,
        /// What happened.
        message: String,
    },
    /// An endpoint does not serve the weights of the preset (RFC 0007
    /// §18.6).
    #[error(
        "the endpoint {endpoint} (model `{model}`) does not serve the weights of `{preset}`: its vectors of \
         {texts} probe texts have a mean cosine of {cosine:.4} with the local model's, below {min}. Other \
         weights, another pooling or a missing end-of-text token give this; nothing was embedded"
    )]
    Probe {
        /// Scheme, host and port of the endpoint.
        endpoint: String,
        /// The model name it was asked for.
        model: String,
        /// The preset it stands in for.
        preset: String,
        /// Mean cosine measured.
        cosine: f32,
        /// The minimum.
        min: f32,
        /// Probe texts compared.
        texts: usize,
    },
    /// Code or a query would leave the process without `allow_remote`.
    #[error("{0}")]
    RemoteNotAllowed(String),
    /// The crate was built without the `embeddings` feature.
    #[error(
        "this build has no embedding runtime (feature `embeddings` is off); \
         rebuild with default features to embed or download weights"
    )]
    NoRuntime,
}

impl Error {
    /// Wraps an I/O error with what was being done.
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io { context: context.into(), source }
    }
}
