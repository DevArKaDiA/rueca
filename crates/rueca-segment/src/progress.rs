//! The progress record of a vectors pass (RFC 0007 §18.4): one JSON file
//! per catalog entry being embedded, `<store>/progress/embed-<entry>.json`,
//! replaced atomically (temporary file, rename) after every batch.
//!
//! ```json
//! {"format": 1, "state": "running", "root": "/src/app",
//!  "preset": "qwen3-0.6b-q8", "model_key": "3f9a1c2b…", "backend": "cpu",
//!  "threads": 9,
//!  "units": {"total": 93210, "cached": 1024, "embedded": 4096},
//!  "tokens": {"done": 812330, "remaining_est": 17650000},
//!  "rate": {"tokens_per_s": 1180.4, "window_s": 300},
//!  "eta_s": 14950, "started_at": 1798243200, "updated_at": 1798243890,
//!  "pid": 48211}
//! ```
//!
//! `<entry>` is the first 16 hex digits of BLAKE3 of the catalog entry's
//! root, which is what identifies an entry (a ref snapshot's root is its
//! export directory). `state` is `running`, `interrupted`, `failed` (with
//! `error`) or `done`. A `running` record whose process is gone and whose
//! `updated_at` is older than [`STALE_AFTER_S`] reads as `interrupted`
//! ([`EmbedProgress::effective_state`]): a killed run cannot say so itself.
//!
//! Readers (`rueca status`, the query engine's `retrieval.eta_s`) never
//! lock: the file is replaced whole.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{Result, store};

/// Record layout version.
pub const PROGRESS_FORMAT: u32 = 1;
/// A `running` record this old whose process is gone reads as `interrupted`.
pub const STALE_AFTER_S: u64 = 600;
/// Time constant of the rate's exponentially weighted mean.
pub const RATE_WINDOW_S: u64 = 300;

/// What the pass is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbedState {
    /// Embedding (or its process died without saying otherwise).
    Running,
    /// Stopped by a signal, or found dead; running the command again resumes.
    Interrupted,
    /// Stopped by an error ([`EmbedProgress::error`]).
    Failed,
    /// Every unit has its vector.
    Done,
}

impl EmbedState {
    /// The state's name in the record.
    pub fn as_str(self) -> &'static str {
        match self {
            EmbedState::Running => "running",
            EmbedState::Interrupted => "interrupted",
            EmbedState::Failed => "failed",
            EmbedState::Done => "done",
        }
    }
}

/// Symbols counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UnitCounts {
    /// Symbols that can have a vector in this snapshot.
    pub total: u64,
    /// Vectors found in the store cache when the pass started.
    pub cached: u64,
    /// Vectors embedded by this pass so far.
    pub embedded: u64,
}

/// Tokens counted and estimated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenCounts {
    /// Tokens embedded by this pass.
    pub done: u64,
    /// Tokens left, estimated from the characters left and the
    /// characters-per-token ratio seen so far.
    pub remaining_est: u64,
}

/// The windowed rate.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rate {
    /// Exponentially weighted mean of tokens per second over the batches
    /// (model load and cache lookup excluded); 0 before the first batch.
    pub tokens_per_s: f64,
    /// The mean's time constant.
    pub window_s: u64,
}

/// The progress record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbedProgress {
    /// [`PROGRESS_FORMAT`].
    pub format: u32,
    /// State as written; readers use [`EmbedProgress::effective_state`].
    pub state: EmbedState,
    /// The catalog entry's root.
    pub root: String,
    /// Preset.
    pub preset: String,
    /// Model key of the segment's vectors.
    pub model_key: String,
    /// `cpu`, `metal`, `cuda`.
    pub backend: String,
    /// Embedding threads.
    pub threads: usize,
    /// Symbols.
    pub units: UnitCounts,
    /// Tokens.
    pub tokens: TokenCounts,
    /// Rate.
    pub rate: Rate,
    /// Seconds until the pass ends at the current rate; `null` until 3
    /// batches or 60 s have passed, and once it is not running.
    pub eta_s: Option<u64>,
    /// When the pass started (Unix seconds).
    pub started_at: u64,
    /// When the record was last written (Unix seconds).
    pub updated_at: u64,
    /// The embedding process.
    pub pid: u32,
    /// Why it failed (`state` = `failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Embed key of the model being embedded: its directory in the store
    /// vector cache, which `rueca vectors gc` keeps while this record
    /// names it. Empty in records written before model switching.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub embed_key: String,
    /// The model the published snapshot serves while this one is being
    /// embedded (a model switch, RFC 0007 §18.5); absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<Serving>,
}

/// The model a snapshot keeps answering with during a model switch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Serving {
    /// Its preset.
    pub preset: String,
    /// Its embed key.
    pub embed_key: String,
    /// Symbols of the snapshot it has a vector for.
    pub units: u64,
}

impl EmbedProgress {
    /// Units with a vector ÷ units, in `[0, 1]` (1 for an empty snapshot).
    pub fn coverage(&self) -> f64 {
        if self.units.total == 0 {
            return 1.0;
        }
        ((self.units.cached + self.units.embedded) as f64 / self.units.total as f64).min(1.0)
    }

    /// The state a reader should show at `now` (Unix seconds): a `running`
    /// record reads as `interrupted` once it is older than
    /// [`STALE_AFTER_S`] and `alive` (whether its process still exists)
    /// says no.
    pub fn effective_state(&self, now: u64, alive: impl FnOnce(u32) -> bool) -> EmbedState {
        match self.state {
            EmbedState::Running if now.saturating_sub(self.updated_at) > STALE_AFTER_S && !alive(self.pid) => {
                EmbedState::Interrupted
            }
            s => s,
        }
    }

    /// [`EmbedProgress::effective_state`] now, on this machine.
    pub fn state_now(&self) -> EmbedState {
        self.effective_state(unix_now(), process_alive)
    }

    /// The ETA a reader should show: the recorded one while the pass is
    /// effectively running, less the seconds since the record was written.
    pub fn eta_now(&self) -> Option<u64> {
        let now = unix_now();
        match self.effective_state(now, process_alive) {
            EmbedState::Running => self.eta_s.map(|e| e.saturating_sub(now.saturating_sub(self.updated_at))),
            _ => None,
        }
    }
}

/// Unix seconds.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Whether a process with this id exists on this machine (always `true`
/// where that cannot be asked, so a record is never declared dead by
/// mistake).
pub fn process_alive(pid: u32) -> bool {
    alive_impl(pid)
}

#[cfg(unix)]
fn alive_impl(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else { return true };
    if pid <= 0 {
        return true;
    }
    // SAFETY: signal 0 delivers nothing; it only checks that the process
    // exists and may be signalled.
    let rc = unsafe { libc::kill(pid, 0) };
    // EPERM: the process exists, owned by someone else.
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn alive_impl(_pid: u32) -> bool {
    true
}

/// The directory of progress records.
pub fn progress_dir(store: &Path) -> PathBuf {
    store.join("progress")
}

/// The record's path for the catalog entry rooted at `root`.
pub fn progress_path(store: &Path, root: &str) -> PathBuf {
    let hex = blake3::hash(root.as_bytes()).to_hex();
    progress_dir(store).join(format!("embed-{}.json", &hex.as_str()[..16]))
}

/// Replaces the record of `p.root` atomically.
///
/// # Errors
///
/// The store cannot be written.
pub fn write_progress(store: &Path, p: &EmbedProgress) -> Result<()> {
    let dir = progress_dir(store);
    std::fs::create_dir_all(&dir)?;
    let bytes = serde_json::to_vec(p).map_err(|e| crate::SegmentError::Other(e.to_string()))?;
    store::atomic_write(&progress_path(store, &p.root), &dir, &bytes)
}

/// The record of the entry rooted at `root`; `None` when there is none, or
/// when it cannot be read as this format (a reader never fails on it).
pub fn read_progress(store: &Path, root: &str) -> Option<EmbedProgress> {
    let bytes = std::fs::read(progress_path(store, root)).ok()?;
    let p: EmbedProgress = serde_json::from_slice(&bytes).ok()?;
    (p.format == PROGRESS_FORMAT && p.root == root).then_some(p)
}

/// Removes the record of `root`, if any.
pub fn remove_progress(store: &Path, root: &str) {
    let _ = std::fs::remove_file(progress_path(store, root));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: EmbedState) -> EmbedProgress {
        EmbedProgress {
            format: PROGRESS_FORMAT,
            state,
            root: "/src/app".into(),
            preset: "qwen3-0.6b-q8".into(),
            model_key: "3f9a1c2b".into(),
            backend: "cpu".into(),
            threads: 9,
            units: UnitCounts { total: 1000, cached: 100, embedded: 150 },
            tokens: TokenCounts { done: 9000, remaining_est: 60000 },
            rate: Rate { tokens_per_s: 1200.0, window_s: RATE_WINDOW_S },
            eta_s: Some(50),
            started_at: 1000,
            updated_at: 2000,
            pid: 4242,
            error: None,
            embed_key: String::new(),
            serving: None,
        }
    }

    #[test]
    fn round_trip_and_layout() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_progress(dir.path(), "/src/app").is_none());
        let p = record(EmbedState::Running);
        write_progress(dir.path(), &p).unwrap();
        assert_eq!(read_progress(dir.path(), "/src/app"), Some(p.clone()));
        // One file per entry, named by its root; nothing left in between.
        let names: Vec<String> = std::fs::read_dir(progress_dir(dir.path()))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with("embed-") && names[0].ends_with(".json") && names[0].len() == 27);
        assert!(read_progress(dir.path(), "/src/other").is_none());
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(progress_path(dir.path(), "/src/app")).unwrap()).unwrap();
        assert_eq!(v["state"], "running");
        assert_eq!(v["units"]["total"], 1000);
        assert_eq!(v["rate"]["window_s"], 300);
        assert!(v.get("error").is_none());
        assert!((p.coverage() - 0.25).abs() < 1e-12);
        remove_progress(dir.path(), "/src/app");
        assert!(read_progress(dir.path(), "/src/app").is_none());
        // A garbled record is "no record".
        std::fs::write(progress_path(dir.path(), "/src/app"), b"{").unwrap();
        assert!(read_progress(dir.path(), "/src/app").is_none());
    }

    #[test]
    fn a_dead_running_record_reads_as_interrupted() {
        let p = record(EmbedState::Running);
        // Fresh: running whatever the process.
        assert_eq!(p.effective_state(2000 + STALE_AFTER_S, |_| false), EmbedState::Running);
        // Old and its process gone: interrupted.
        assert_eq!(p.effective_state(2001 + STALE_AFTER_S, |_| false), EmbedState::Interrupted);
        // Old but alive (a slow batch): still running.
        assert_eq!(p.effective_state(2001 + STALE_AFTER_S, |_| true), EmbedState::Running);
        // Other states are what they say.
        for s in [EmbedState::Interrupted, EmbedState::Failed, EmbedState::Done] {
            assert_eq!(record(s).effective_state(u64::MAX, |_| false), s);
        }
        assert!(process_alive(std::process::id()));
    }
}
