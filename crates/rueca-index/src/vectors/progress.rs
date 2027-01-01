//! Rate, ETA and the progress record of a vectors pass (RFC 0007 §18.4).
//!
//! - **Counted:** symbols (total, cached, embedded) and tokens. Tokens are
//!   the unit of work: a 500-token body costs about 25× a 20-token
//!   signature.
//! - **Rate** ([`RateEstimator`]): an exponentially weighted mean of
//!   tokens/s per batch, weight `1 − exp(−Δt / τ)`, τ = 5 min. Only the
//!   time spent embedding counts: not the model load, not the cache lookup.
//! - **Remaining tokens** ([`Remaining`]) are estimated, not counted:
//!   characters left ÷ the characters-per-token ratio seen so far (3.5
//!   before the first batch), each text capped at the token budget.
//!   Batches are in key order, which is hash order, so the batches done are
//!   a uniform sample of the whole.
//! - **ETA** = remaining tokens ÷ rate; none until 3 batches or 60 s of
//!   embedding have passed.

use std::path::{Path, PathBuf};

use rueca_embed::ModelMeta;
use rueca_segment::progress::{
    EmbedProgress, EmbedState, PROGRESS_FORMAT, RATE_WINDOW_S, Rate, TokenCounts, UnitCounts, read_progress, unix_now,
    write_progress,
};
use tracing::warn;

/// Characters per token assumed before any batch is measured (RFC 0007
/// §8.4).
pub const CHARS_PER_TOKEN: f64 = 3.5;
/// Batches before an ETA is given.
pub const ETA_MIN_BATCHES: u32 = 3;
/// Seconds of embedding after which an ETA is given whatever the batches.
pub const ETA_MIN_SECS: f64 = 60.0;

/// The windowed rate of a pass and the ETA it gives.
#[derive(Debug, Clone, PartialEq)]
pub struct RateEstimator {
    tau: f64,
    rate: Option<f64>,
    batches: u32,
    secs: f64,
}

impl Default for RateEstimator {
    fn default() -> Self {
        RateEstimator::new(RATE_WINDOW_S as f64)
    }
}

impl RateEstimator {
    /// An estimator with time constant `tau` seconds.
    #[must_use]
    pub fn new(tau: f64) -> RateEstimator {
        RateEstimator { tau: tau.max(1e-9), rate: None, batches: 0, secs: 0.0 }
    }

    /// One batch: `tokens` embedded in `secs` seconds.
    pub fn observe(&mut self, tokens: u64, secs: f64) {
        let secs = secs.max(1e-9);
        let inst = tokens as f64 / secs;
        self.rate = Some(match self.rate {
            None => inst,
            Some(r) => r + (1.0 - (-secs / self.tau).exp()) * (inst - r),
        });
        self.batches += 1;
        self.secs += secs;
    }

    /// Tokens per second; 0 before the first batch.
    #[must_use]
    pub fn rate(&self) -> f64 {
        self.rate.unwrap_or(0.0)
    }

    /// Seconds to embed `remaining` tokens at the current rate; `None`
    /// until [`ETA_MIN_BATCHES`] batches or [`ETA_MIN_SECS`] seconds.
    #[must_use]
    pub fn eta(&self, remaining: u64) -> Option<u64> {
        let warm = self.batches >= ETA_MIN_BATCHES || self.secs >= ETA_MIN_SECS;
        let r = self.rate.filter(|r| warm && *r > 0.0)?;
        Some((remaining as f64 / r).ceil() as u64)
    }
}

/// The tokens left, estimated from the characters left.
#[derive(Debug, Clone, PartialEq)]
pub struct Remaining {
    /// Characters (bytes) of every text of the pass, in embedding order.
    chars: Vec<u64>,
    /// Texts embedded.
    next: usize,
    /// Characters and tokens of the embedded texts the budget did not cut.
    plain: (u64, u64),
}

impl Remaining {
    /// A pass over texts of these sizes, in embedding order.
    #[must_use]
    pub fn new(chars: Vec<u64>) -> Remaining {
        Remaining { chars, next: 0, plain: (0, 0) }
    }

    /// The next `tokens.len()` texts were embedded with these token
    /// counts; `cap` is the token budget.
    pub fn observe(&mut self, tokens: &[u64], cap: u64) {
        for (&c, &t) in self.chars[self.next..].iter().zip(tokens) {
            if t < cap {
                self.plain.0 += c;
                self.plain.1 += t;
            }
        }
        self.next = (self.next + tokens.len()).min(self.chars.len());
    }

    /// Characters per token seen so far ([`CHARS_PER_TOKEN`] before any).
    #[must_use]
    pub fn ratio(&self) -> f64 {
        if self.plain.0 > 0 && self.plain.1 > 0 { self.plain.0 as f64 / self.plain.1 as f64 } else { CHARS_PER_TOKEN }
    }

    /// Estimated tokens of the texts left, each capped at `cap`.
    #[must_use]
    pub fn tokens(&self, cap: u64) -> u64 {
        let ratio = self.ratio();
        self.chars[self.next..].iter().map(|&c| ((c as f64 / ratio).ceil() as u64).clamp(1, cap.max(1))).sum()
    }

    /// Texts embedded.
    #[must_use]
    pub fn done(&self) -> u64 {
        self.next as u64
    }
}

/// What a pass knows when it starts.
pub(crate) struct Start<'a> {
    pub root: &'a str,
    pub meta: &'a ModelMeta,
    pub model_key: &'a str,
    pub total: u64,
    pub cached: u64,
    /// The model the first publication keeps serving (a model switch).
    pub serving: Option<rueca_segment::progress::Serving>,
}

/// Keeps the progress record of one pass.
pub(crate) struct Tracker {
    store: PathBuf,
    record: EmbedProgress,
    rate: RateEstimator,
    remaining: Remaining,
    cap: u64,
    sink: Option<super::ProgressSink>,
    warned: bool,
}

impl Tracker {
    /// Writes the `running` record of a pass about to embed texts of
    /// `chars` characters (in embedding order).
    pub(crate) fn start(store: &Path, start: Start<'_>, chars: Vec<u64>, sink: Option<super::ProgressSink>) -> Tracker {
        let now = unix_now();
        let remaining = Remaining::new(chars);
        let cap = start.meta.token_budget as u64;
        let backend = serde_json::to_value(start.meta.backend)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let record = EmbedProgress {
            format: PROGRESS_FORMAT,
            state: EmbedState::Running,
            root: start.root.to_string(),
            preset: start.meta.preset.clone(),
            model_key: start.model_key.to_string(),
            backend,
            threads: start.meta.threads,
            units: UnitCounts { total: start.total, cached: start.cached, embedded: 0 },
            tokens: TokenCounts { done: 0, remaining_est: remaining.tokens(cap) },
            rate: Rate { tokens_per_s: 0.0, window_s: RATE_WINDOW_S },
            eta_s: None,
            started_at: now,
            updated_at: now,
            pid: std::process::id(),
            error: None,
            embed_key: start.meta.embed_key.to_string(),
            serving: start.serving,
        };
        let mut t = Tracker {
            store: store.to_path_buf(),
            record,
            rate: RateEstimator::default(),
            remaining,
            cap,
            sink,
            warned: false,
        };
        t.write();
        t
    }

    /// One batch embedded in `secs` seconds; `tokens` per text.
    pub(crate) fn batch(&mut self, tokens: &[u64], secs: f64) -> &EmbedProgress {
        let sum: u64 = tokens.iter().sum();
        self.rate.observe(sum, secs);
        self.remaining.observe(tokens, self.cap);
        let left = self.remaining.tokens(self.cap);
        self.record.units.embedded = self.remaining.done();
        self.record.tokens = TokenCounts { done: self.record.tokens.done + sum, remaining_est: left };
        self.record.rate.tokens_per_s = (self.rate.rate() * 10.0).round() / 10.0;
        self.record.eta_s = self.rate.eta(left);
        self.record.updated_at = unix_now();
        self.write();
        &self.record
    }

    /// The pass stopped short: `interrupted` or `failed`.
    pub(crate) fn finish(&mut self, state: EmbedState, error: Option<String>) {
        self.record.state = state;
        self.record.error = error;
        self.record.eta_s = None;
        self.record.updated_at = unix_now();
        self.write();
    }

    /// The snapshot was republished with this model's vectors before the
    /// end: nothing else is served any more.
    pub(crate) fn flipped(&mut self) {
        self.record.serving = None;
        self.record.updated_at = unix_now();
        self.write();
    }

    pub(crate) fn embedded(&self) -> u64 {
        self.record.units.embedded
    }

    pub(crate) fn tokens(&self) -> u64 {
        self.record.tokens.done
    }

    fn write(&mut self) {
        if let Err(e) = write_progress(&self.store, &self.record)
            && !self.warned
        {
            warn!("vectors: cannot write the progress record: {e}");
            self.warned = true;
        }
        if let Some(sink) = &self.sink {
            sink(&self.record);
        }
    }
}

/// The snapshot of `root` is fully covered: its progress record, if it has
/// one, becomes `done` (a run that embedded nothing and has no record
/// writes none).
pub(crate) fn mark_done(store: &Path, root: &str, total: u64, embedded: u64, held: bool) {
    let Some(mut p) = read_progress(store, root) else { return };
    if p.state == EmbedState::Done && embedded == 0 && (held || p.serving.is_none()) {
        return;
    }
    if !held {
        p.serving = None;
    }
    p.state = EmbedState::Done;
    p.error = None;
    p.eta_s = None;
    p.units.total = total;
    if p.pid != std::process::id() || embedded == 0 {
        // Another run finished what this record's run started.
        p.units.cached = total - embedded.min(total);
        p.units.embedded = embedded.min(total);
        p.pid = std::process::id();
    }
    p.tokens.remaining_est = 0;
    p.updated_at = unix_now();
    if let Err(e) = write_progress(store, &p) {
        warn!("vectors: cannot write the progress record: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eta_waits_for_three_batches_or_a_minute() {
        let mut r = RateEstimator::default();
        assert_eq!((r.rate(), r.eta(1000)), (0.0, None));
        r.observe(1000, 1.0);
        r.observe(1000, 1.0);
        assert_eq!(r.eta(5000), None);
        r.observe(1000, 1.0);
        // A steady 1,000 tokens/s.
        assert!((r.rate() - 1000.0).abs() < 1e-6);
        assert_eq!(r.eta(5000), Some(5));
        assert_eq!(r.eta(0), Some(0));
        // One slow batch of a minute is enough.
        let mut slow = RateEstimator::default();
        slow.observe(6000, 60.0);
        assert_eq!(slow.eta(1000), Some(10));
    }

    #[test]
    fn rate_is_an_exponentially_weighted_mean() {
        let mut r = RateEstimator::new(300.0);
        r.observe(3000, 3.0);
        // A batch of Δt = 300 s at 500 tokens/s moves the mean by 1 − 1/e.
        r.observe(150_000, 300.0);
        let w = 1.0 - (-1.0_f64).exp();
        assert!((r.rate() - (1000.0 + w * (500.0 - 1000.0))).abs() < 1e-6, "{}", r.rate());
        // Short batches barely move it; many of them converge.
        let mut r = RateEstimator::new(300.0);
        r.observe(1000, 1.0);
        r.observe(2000, 1.0);
        assert!(r.rate() > 1000.0 && r.rate() < 1010.0);
        for _ in 0..3000 {
            r.observe(2000, 1.0);
        }
        assert!((r.rate() - 2000.0).abs() < 1.0);
    }

    #[test]
    fn remaining_tokens_follow_the_ratio_seen() {
        // 4 texts of 350 characters, then 4 of 7,000 (cut at the budget).
        let mut rem = Remaining::new(vec![350, 350, 350, 350, 7000, 7000, 7000, 7000]);
        // Before any batch: 3.5 characters per token, capped at 512.
        assert_eq!(rem.tokens(512), 4 * 100 + 4 * 512);
        // The model says 5 characters per token.
        rem.observe(&[70, 70], 512);
        assert!((rem.ratio() - 5.0).abs() < 1e-9);
        assert_eq!((rem.done(), rem.tokens(512)), (2, 2 * 70 + 4 * 512));
        // A cut text says nothing about the ratio.
        rem.observe(&[70, 70, 512], 512);
        assert!((rem.ratio() - 5.0).abs() < 1e-9);
        assert_eq!(rem.tokens(512), 3 * 512);
        rem.observe(&[512, 512, 512], 512);
        assert_eq!((rem.done(), rem.tokens(512)), (8, 0));
    }
}
