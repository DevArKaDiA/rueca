//! The reranker stage of `search_symbols` (RFC 0007 §7.5, §18.5): when the
//! deployer turns it on (`RUECA_RERANK`, `[retrieval] rerank`), a
//! cross-encoder scores the first `K` candidates of the first stage against
//! the query, in every mode (`lexical`, `hybrid`, `semantic`). It is off by
//! default, and a call cannot turn it on: it costs seconds of the
//! deployer's CPU.
//!
//! - **Candidate text**: the symbol's canonical text (the one its vector
//!   embeds, `rueca_segment::canonical`) cut to 256 tokens, rebuilt from
//!   the content packs at query time.
//! - **Final order**: the reranker's order for the first K (ties keep the
//!   first-stage order), the first-stage order below. Paging reads that
//!   one ranking: a page past K is the first stage's.
//! - **Scores** stay monotone with the order: a reranked candidate's score
//!   is the reranker's relevance `p ∈ [0, 1]`; a candidate below K keeps
//!   its first-stage score scaled under half the lowest reranked `p`.
//! - **An endpoint** (`RUECA_RERANK_ENDPOINT`) replaces the local weights:
//!   the query and the candidates' text go to that server, which needs
//!   `[retrieval] allow_remote = true` in the store's `rueca.toml`, and
//!   the answer says so (`retrieval.remote` holds `"rerank"`).
//! - **Where it runs**: on the query budget (`rueca_embed::budget`), the
//!   CPU with a few threads unless `RUECA_EMBED_QUERY_BACKEND=auto`.
//! - **When it cannot run** (no weights, a bad setting, a runtime
//!   failure), the first-stage order is kept and `retrieval.warnings` says
//!   why; a failed load is remembered for the process.
//! - **With the stage off**, nothing here runs and answers are the first
//!   stage's, byte for byte.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use rueca_embed::{RerankOptions, RerankSettings, Reranker, Role};
use serde_json::{Value, json};

use crate::hybrid::{RankedNodes, Retrieval};
use crate::{Engine, Selection};

/// Tokens of a candidate's text (RFC 0007 §7.5).
pub const RERANK_TEXT_TOKENS: usize = rueca_embed::rerank::DEFAULT_RERANK_DOC_TOKENS;

/// Loads the reranker the settings name.
pub trait RerankerLoader: Send + Sync {
    /// The reranker of `settings`.
    ///
    /// # Errors
    ///
    /// Missing weights, an unknown preset or one of another role, runtime
    /// failures.
    fn load(&self, settings: &RerankSettings) -> anyhow::Result<Arc<dyn Reranker>>;
}

/// The rerankers of `rueca-embed`: a catalogue entry with its weights from
/// the store's model cache.
#[derive(Debug, Clone)]
pub struct PresetRerankerLoader {
    /// The store (its `models/`, or `$RUECA_MODEL_DIR`).
    pub store: PathBuf,
}

impl RerankerLoader for PresetRerankerLoader {
    fn load(&self, settings: &RerankSettings) -> anyhow::Result<Arc<dyn Reranker>> {
        if let Some(endpoint) = &settings.endpoint {
            // The query and the candidates' text go to the server: only
            // with `allow_remote` (RFC 0007 §18.6).
            let file = self.store.join(rueca_embed::config::CONFIG_FILE);
            let sends = format!("each query and the text of its first candidates to {}", endpoint.origin());
            rueca_embed::remote_gate(
                rueca_embed::RetrievalConfig::load(&self.store)?.remote_allowed(),
                rueca_embed::RemoteUse {
                    asked_by: rueca_embed::endpoint::RERANK_ENDPOINT_ENV,
                    sends: &sends,
                    file: &file.to_string_lossy(),
                },
            )?;
            return Ok(Arc::from(rueca_embed::backend::endpoint_reranker(endpoint.clone())?));
        }
        if let Some(name) = settings.preset.as_deref().filter(|p| rueca_embed::is_remote_preset(p)) {
            // A provider reranker: the same rule, and its API key.
            let spec = rueca_embed::provider::RemoteSpec::parse(name)?;
            let sends = spec.map(|s| s.sends()).unwrap_or_default();
            let file = self.store.join(rueca_embed::config::CONFIG_FILE);
            let asked_by = format!("the reranker `{name}`");
            rueca_embed::remote_gate(
                rueca_embed::RetrievalConfig::load(&self.store)?.remote_allowed(),
                rueca_embed::RemoteUse { asked_by: &asked_by, sends: &sends, file: &file.to_string_lossy() },
            )?;
            return Ok(Arc::from(rueca_embed::backend::remote_reranker(name)?));
        }
        let cache = rueca_embed::ModelCache::for_store(&self.store);
        let catalogue = rueca_embed::catalogue()?;
        let preset = match &settings.preset {
            Some(name) => catalogue.reranker(name)?,
            // The first reranker whose weights are at hand; else the first
            // one, whose error says how to get them.
            None => {
                let all: Vec<_> = catalogue.presets().into_iter().filter(|p| p.role == Role::Reranker).collect();
                let ready = all.iter().find(|p| cache.resolve(p).is_ok());
                *ready.or(all.first()).ok_or_else(|| anyhow::anyhow!("the catalogue has no reranker"))?
            }
        };
        // The query budget (RFC 0007 §18.3): a few CPU threads by default,
        // so a bulk job's GPU never delays an answer.
        let budget_settings = rueca_embed::budget::Settings::load(&self.store).unwrap_or_else(|e| {
            tracing::warn!("reranker: {e}; using the default thread budget");
            rueca_embed::budget::Settings::default()
        });
        let budget = budget_settings.query(rueca_embed::budget::Cores::detect());
        let opts = RerankOptions { threads: Some(budget.threads), cpu: budget.cpu, ..RerankOptions::default() };
        Ok(Arc::from(rueca_embed::backend::load_reranker(&cache, preset, &opts)?))
    }
}

/// A reranker loaded once per process, or why it could not be.
pub(crate) type RerankerSlot = Result<Arc<dyn Reranker>, String>;

/// `retrieval.reranker` of the envelope.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RerankInfo {
    /// `preset:model-key-prefix`.
    pub model: String,
    /// Candidates scored.
    pub k: usize,
}

impl RerankInfo {
    pub fn to_json(&self) -> Value {
        json!({"model": self.model, "k": self.k})
    }
}

/// The final order and scores of a reranked pool (see the module docs):
/// `hits` sorted by first-stage score, `scores` the reranker's for its
/// first `scores.len()` entries.
pub(crate) fn apply_rerank(hits: &mut RankedNodes, scores: &[f32]) {
    let k = scores.len().min(hits.len());
    let mut head: Vec<((usize, u32, f64), f32)> = hits[..k].iter().copied().zip(scores.iter().copied()).collect();
    // Stable: ties keep the first-stage order.
    head.sort_by(|a, b| b.1.total_cmp(&a.1));
    let floor = head.last().map_or(0.0, |h| f64::from(h.1).max(0.0)) * 0.5;
    let top_rest = hits[k..].iter().map(|h| h.2).fold(0.0_f64, f64::max);
    for (slot, ((vi, n, _), p)) in hits.iter_mut().zip(head) {
        *slot = (vi, n, f64::from(p));
    }
    for h in &mut hits[k..] {
        h.2 = if top_rest > 0.0 { (h.2 / top_rest).max(0.0) * floor } else { 0.0 };
    }
}

impl Engine {
    /// How many candidates this engine reranks: `None` when the stage is
    /// off. A stage that is on with a setting out of range counts as on,
    /// so that the answer can say why nothing was reranked.
    pub(crate) fn rerank_k(&self) -> Option<usize> {
        match &self.rerank {
            Ok(s) => s.on.then_some(s.k),
            Err(_) => Some(rueca_embed::rerank::DEFAULT_RERANK_K),
        }
    }

    /// Reranks the first `k` of `hits` (in first-stage order) in place.
    pub(crate) fn rerank_stage(
        &self,
        sel: &Selection,
        query: &str,
        hits: &mut RankedNodes,
        k: usize,
        retrieval: &mut Retrieval,
    ) -> anyhow::Result<()> {
        let k = k.min(hits.len());
        if k == 0 {
            return Ok(());
        }
        self.deadline.check()?;
        let outcome = self.reranker().and_then(|r| {
            let texts = candidate_texts(sel, &hits[..k])?;
            let docs: Vec<&str> = texts.iter().map(String::as_str).collect();
            let started = Instant::now();
            let scores = r.rerank(query, &docs)?;
            anyhow::ensure!(scores.len() == k, "the reranker returned {} scores for {k} documents", scores.len());
            tracing::debug!(preset = r.preset(), k, ms = started.elapsed().as_millis() as u64, "reranked");
            Ok((r, scores))
        });
        match outcome {
            Ok((r, scores)) => {
                apply_rerank(hits, &scores);
                let key = r.model_key();
                retrieval.reranker =
                    Some(RerankInfo { model: format!("{}:{}", r.preset(), key.get(..8).unwrap_or(key)), k });
                if r.remote() {
                    retrieval.remote.push("rerank");
                }
            }
            Err(e) => retrieval.warnings.push(format!("reranking unavailable, first-stage order kept: {e:#}")),
        }
        Ok(())
    }

    /// The process's reranker, loaded once (a failure is remembered too).
    fn reranker(&self) -> anyhow::Result<Arc<dyn Reranker>> {
        let settings = self.rerank.as_ref().map_err(|e| anyhow::anyhow!(e.clone()))?;
        let mut slot = self.reranker.lock().unwrap_or_else(|p| p.into_inner());
        let loaded = slot.get_or_insert_with(|| {
            let t = Instant::now();
            let r = self.rerank_loader.load(settings).map_err(|e| format!("{e:#}"));
            match &r {
                Ok(r) => tracing::debug!(preset = r.preset(), ms = t.elapsed().as_millis() as u64, "reranker load"),
                Err(e) => tracing::warn!("reranking unavailable: {e}"),
            }
            r
        });
        loaded.clone().map_err(|e| anyhow::anyhow!(e))
    }
}

/// The canonical text of each candidate, read per snapshot.
fn candidate_texts(sel: &Selection, hits: &[(usize, u32, f64)]) -> anyhow::Result<Vec<String>> {
    let mut by_view: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, h) in hits.iter().enumerate() {
        by_view.entry(h.0).or_default().push(i);
    }
    let mut out = vec![String::new(); hits.len()];
    for (vi, idx) in by_view {
        let nodes: Vec<_> = idx.iter().map(|&i| hits[i].1).collect();
        let texts = sel.views[vi].seg.canonical_texts(&nodes, RERANK_TEXT_TOKENS)?;
        for (i, t) in idx.into_iter().zip(texts) {
            out[i] = t;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reranked_head_then_scaled_tail() {
        let mut hits = vec![(0, 1, 9.0), (0, 2, 8.0), (0, 3, 7.0), (0, 4, 4.0), (0, 5, 2.0)];
        apply_rerank(&mut hits, &[0.1, 0.9, 0.1]);
        let order: Vec<u32> = hits.iter().map(|h| h.1).collect();
        // Reranker order on top (the tie keeps the first-stage order), then
        // the first stage.
        assert_eq!(order, vec![2, 1, 3, 4, 5]);
        let s: Vec<f64> = hits.iter().map(|h| h.2).collect();
        assert!(s.windows(2).all(|w| w[0] >= w[1]), "{s:?}");
        assert!((s[0] - 0.9).abs() < 1e-6 && (s[3] - 0.05).abs() < 1e-9 && (s[4] - 0.025).abs() < 1e-9);
        // K beyond the pool, and an empty pool.
        let mut one = vec![(1, 7, 3.0)];
        apply_rerank(&mut one, &[0.4]);
        assert_eq!(one, vec![(1, 7, f64::from(0.4_f32))]);
        apply_rerank(&mut Vec::new(), &[]);
    }

    #[test]
    fn the_envelope_names_the_model_and_k() {
        let r = RerankInfo { model: "p:01234567".into(), k: 20 };
        assert_eq!(r.to_json(), json!({"model": "p:01234567", "k": 20}));
    }
}
