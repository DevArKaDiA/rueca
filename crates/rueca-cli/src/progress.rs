//! What `rueca index --embed` and `rueca status` show of a vectors pass
//! (RFC 0007 §18.4), and how the pass is interrupted.
//!
//! - **On a terminal**: one line on stderr, rewritten in place after every
//!   batch: `vectors: 5,120 / 93,210 symbols (5.5%) · 1,180 tok/s · 9
//!   threads cpu · ETA 4 h 09 min`. Elsewhere the pass's `info` log line
//!   per batch carries the same numbers.
//! - **SIGINT / SIGTERM** while the pass runs: the batch in flight is
//!   finished and appended, the progress record is marked `interrupted`
//!   and the command exits with status 130; running it again resumes. A
//!   second signal, or one outside the pass, ends the process at once.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rueca_index::EmbedConfig;
use rueca_segment::progress::{EmbedProgress, EmbedState};

/// Exit status after an interruption: 128 + SIGINT, as a shell reports it.
pub const INTERRUPTED_STATUS: u8 = 130;

/// The progress line and the signal handlers of one vectors pass.
pub struct Ui {
    drawn: Arc<AtomicBool>,
    /// A signal ends the process at once (the pass is not running).
    immediate: Arc<AtomicBool>,
}

/// Plugs the progress line (on a terminal) and the interruption flag into
/// `cfg`, and installs the signal handlers.
pub fn attach(cfg: &mut EmbedConfig) -> Ui {
    let drawn = Arc::new(AtomicBool::new(false));
    let immediate = Arc::new(AtomicBool::new(true));
    let requested = Arc::new(AtomicBool::new(false));
    install_handlers(&immediate, &requested);
    let terminal = std::io::stderr().is_terminal();
    let (line_drawn, pass_running) = (drawn.clone(), immediate.clone());
    cfg.hooks.interrupt = Some(requested);
    cfg.hooks.progress = Some(Arc::new(move |p: &EmbedProgress| {
        // From its first record to its last, the pass stops between
        // batches; outside it a signal keeps its default meaning.
        pass_running.store(p.state != EmbedState::Running, Ordering::SeqCst);
        if terminal {
            let mut err = std::io::stderr().lock();
            let _ = write!(err, "\r\x1b[2K{}", line(p));
            let _ = err.flush();
            line_drawn.store(true, Ordering::SeqCst);
        }
    }));
    Ui { drawn, immediate }
}

impl Ui {
    /// Ends the progress line and gives signals their default meaning back.
    pub fn finish(&self) {
        self.immediate.store(true, Ordering::SeqCst);
        if self.drawn.swap(false, Ordering::SeqCst) {
            eprintln!();
        }
    }
}

#[cfg(unix)]
fn install_handlers(immediate: &Arc<AtomicBool>, requested: &Arc<AtomicBool>) {
    use signal_hook::consts::{SIGINT, SIGTERM};
    for sig in [SIGINT, SIGTERM] {
        // In order: outside the pass, or on a second signal, exit; else
        // ask the pass to stop after its batch.
        let status = i32::from(INTERRUPTED_STATUS);
        let _ = signal_hook::flag::register_conditional_shutdown(sig, status, immediate.clone());
        let _ = signal_hook::flag::register_conditional_shutdown(sig, status, requested.clone());
        let _ = signal_hook::flag::register(sig, requested.clone());
    }
}

#[cfg(not(unix))]
fn install_handlers(_immediate: &Arc<AtomicBool>, _requested: &Arc<AtomicBool>) {}

/// `93210` → `93,210`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `14950` → `4 h 09 min`; `540` → `9 min`; `45` → `45 s`.
pub fn human_eta(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs.div_ceil(60)),
        _ => {
            let mins = secs.div_ceil(60);
            format!("{} h {:02} min", mins / 60, mins % 60)
        }
    }
}

/// `5.5%`; never `100.0%` while something is missing.
pub fn percent(coverage: f64) -> String {
    let p = (coverage * 1000.0).round() / 10.0;
    format!("{:.1}%", if coverage < 1.0 { p.min(99.9) } else { 100.0 })
}

/// The progress line of a running pass.
pub fn line(p: &EmbedProgress) -> String {
    let done = p.units.cached + p.units.embedded;
    let eta = p.eta_s.map_or_else(|| "ETA …".to_string(), |s| format!("ETA {}", human_eta(s)));
    // During a model switch: what answers meanwhile (RFC 0007 §18.5).
    let serving = p.serving.as_ref().map_or_else(String::new, |s| format!(" · serving {}", s.preset));
    format!(
        "vectors: {} / {} symbols ({}) · {} tok/s · {} thread{} {} · {eta}{serving}",
        thousands(done),
        thousands(p.units.total),
        percent(p.coverage()),
        thousands(p.rate.tokens_per_s.round() as u64),
        p.threads,
        if p.threads == 1 { "" } else { "s" },
        p.backend,
    )
}

/// The `VECTORS` cell of `rueca status` for an entry whose pass is not
/// done: `preset 5.5% (ETA 4 h 09 min)`, `preset 5.5% interrupted`.
///
/// During a model switch (RFC 0007 §18.5) it shows both models: the one
/// the snapshot still serves, with the share of the symbols it covers
/// (`served`: vectors, symbols that can have one), then the one being
/// embedded: `qwen3-0.6b-q8 98.9% → coderank-137m 41.0% (ETA 22 min)`.
pub fn status_cell(p: &EmbedProgress, served: Option<(u64, u64)>) -> String {
    let pct = percent(p.coverage());
    let target = match p.state_now() {
        EmbedState::Running => match p.eta_now() {
            Some(eta) => format!("{} {pct} (ETA {})", p.preset, human_eta(eta)),
            None => format!("{} {pct} (embedding)", p.preset),
        },
        EmbedState::Interrupted => format!("{} {pct} interrupted", p.preset),
        EmbedState::Failed => format!("{} {pct} failed", p.preset),
        EmbedState::Done => p.preset.clone(),
    };
    match &p.serving {
        Some(s) => {
            let (have, of) = served.unwrap_or((s.units, p.units.total));
            let share = if of == 0 { 1.0 } else { have as f64 / of as f64 };
            format!("{} {} → {target}", s.preset, percent(share))
        }
        None => target,
    }
}

/// The record as `rueca status --json` shows it: as written, with `state`
/// and `eta_s` as they read now (a dead run is `interrupted`).
pub fn status_json(p: &EmbedProgress) -> serde_json::Value {
    let mut v = serde_json::to_value(p).unwrap_or_default();
    v["state"] = serde_json::json!(p.state_now().as_str());
    v["eta_s"] = serde_json::json!(p.eta_now());
    v["coverage"] = serde_json::json!((p.coverage() * 1000.0).round() / 1000.0);
    v
}

#[cfg(test)]
mod tests {
    use rueca_segment::progress::{PROGRESS_FORMAT, Rate, TokenCounts, UnitCounts, unix_now};

    use super::*;

    fn record() -> EmbedProgress {
        EmbedProgress {
            format: PROGRESS_FORMAT,
            state: EmbedState::Running,
            root: "/src/app".into(),
            preset: "qwen3-0.6b-q8".into(),
            model_key: "3f9a1c2b".into(),
            backend: "cpu".into(),
            threads: 9,
            units: UnitCounts { total: 93_210, cached: 1024, embedded: 4096 },
            tokens: TokenCounts { done: 812_330, remaining_est: 17_650_000 },
            rate: Rate { tokens_per_s: 1180.4, window_s: 300 },
            eta_s: Some(14_950),
            started_at: unix_now(),
            updated_at: unix_now(),
            pid: std::process::id(),
            error: None,
            embed_key: String::new(),
            serving: None,
        }
    }

    #[test]
    fn progress_line() {
        let mut p = record();
        assert_eq!(line(&p), "vectors: 5,120 / 93,210 symbols (5.5%) · 1,180 tok/s · 9 threads cpu · ETA 4 h 10 min");
        p.eta_s = None;
        p.threads = 1;
        p.units = UnitCounts { total: 700, cached: 0, embedded: 0 };
        p.rate.tokens_per_s = 0.0;
        assert_eq!(line(&p), "vectors: 0 / 700 symbols (0.0%) · 0 tok/s · 1 thread cpu · ETA …");
    }

    #[test]
    fn formatting() {
        assert_eq!(
            (thousands(0), thousands(999), thousands(1000), thousands(1_234_567)),
            ("0".into(), "999".into(), "1,000".into(), "1,234,567".into())
        );
        assert_eq!(human_eta(45), "45 s");
        assert_eq!(human_eta(540), "9 min");
        assert_eq!(human_eta(14_940), "4 h 09 min");
        assert_eq!(human_eta(3600), "1 h 00 min");
        assert_eq!(percent(0.0549), "5.5%");
        assert_eq!(percent(0.99999), "99.9%");
        assert_eq!(percent(1.0), "100.0%");
    }

    #[test]
    fn status_cells() {
        let mut p = record();
        assert_eq!(status_cell(&p, None), "qwen3-0.6b-q8 5.5% (ETA 4 h 10 min)");
        p.eta_s = None;
        assert_eq!(status_cell(&p, None), "qwen3-0.6b-q8 5.5% (embedding)");
        p.state = EmbedState::Interrupted;
        assert_eq!(status_cell(&p, None), "qwen3-0.6b-q8 5.5% interrupted");
        p.state = EmbedState::Failed;
        assert_eq!(status_cell(&p, None), "qwen3-0.6b-q8 5.5% failed");
        // A model switch names what still answers, then what is on its way.
        p.state = EmbedState::Running;
        p.eta_s = Some(1320);
        p.preset = "coderank-137m".into();
        p.serving = Some(rueca_segment::progress::Serving {
            preset: "qwen3-0.6b-q8".into(),
            embed_key: "ab".into(),
            units: 98_900,
        });
        assert_eq!(status_cell(&p, Some((98_900, 100_000))), "qwen3-0.6b-q8 98.9% → coderank-137m 5.5% (ETA 22 min)");
        p.serving = None;
        p.preset = "qwen3-0.6b-q8".into();
        p.eta_s = None;
        p.state = EmbedState::Failed;
        // A running record of a process long gone reads as interrupted.
        let mut dead = record();
        dead.updated_at -= 3600;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        dead.pid = child.id();
        assert_eq!(status_cell(&dead, None), "qwen3-0.6b-q8 5.5% interrupted");
        let v = status_json(&dead);
        assert_eq!(
            (&v["state"], &v["eta_s"], &v["coverage"]),
            (&serde_json::json!("interrupted"), &serde_json::Value::Null, &serde_json::json!(0.055))
        );
    }
}
