//! The CPU-first runtime through the command line (RFC 0007 §18.3, §18.4).
//!
//! - Without weights (always runs): the thread budget's environment
//!   variables are validated, `rueca status` shows a vectors pass that is
//!   not done, lexical answers report its coverage, and indexing without
//!   `--embed` forgets it.
//! - With the real default model (`RUECA_EMBED_TESTS=1` and the
//!   `qwen3-0.6b-q8` weights pulled): SIGINT during `rueca index --embed`
//!   finishes the batch in flight, exits with status 130, and the same
//!   command embeds only what is missing; a one-file change keeps the
//!   answers hybrid.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{python_project, rueca, write};
use rueca_segment::progress::{
    EmbedProgress, EmbedState, PROGRESS_FORMAT, Rate, TokenCounts, UnitCounts, read_progress, unix_now, write_progress,
};
use serde_json::{Value, json};

fn json_of(out: &std::process::Output) -> Value {
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn thread_budget_variables_are_validated() {
    let p = python_project();
    for (var, value) in [
        ("RUECA_EMBED_THREADS", "0"),
        ("RUECA_EMBED_RESERVE_CORES", "some"),
        ("RUECA_EMBED_NICE", "40"),
        ("RUECA_EMBED_BACKEND", "vulkan"),
    ] {
        let out = rueca(&p.store).env(var, value).arg("index").arg(&p.root).arg("--embed").output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains(var), "{var}={value}: {err}");
    }
    // Nothing was published, and a lexical run ignores the variables.
    assert!(
        json_of(&rueca(&p.store).args(["--json", "status"]).output().unwrap())["roots"].as_array().unwrap().is_empty()
    );
    let out = rueca(&p.store).env("RUECA_EMBED_THREADS", "0").arg("index").arg(&p.root).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

fn record(root: &Path, state: EmbedState) -> EmbedProgress {
    EmbedProgress {
        format: PROGRESS_FORMAT,
        state,
        root: root.to_string_lossy().into_owned(),
        preset: "qwen3-0.6b-q8".into(),
        model_key: "3f9a1c2b".into(),
        backend: "cpu".into(),
        threads: 9,
        units: UnitCounts { total: 1000, cached: 100, embedded: 150 },
        tokens: TokenCounts { done: 9000, remaining_est: 60_000 },
        rate: Rate { tokens_per_s: 1200.0, window_s: 300 },
        eta_s: None,
        started_at: unix_now(),
        updated_at: unix_now(),
        pid: std::process::id(),
        error: None,
        embed_key: String::new(),
        serving: None,
    }
}

#[test]
fn status_and_answers_show_a_pass_that_is_not_done() {
    let p = python_project();
    assert!(rueca(&p.store).arg("index").arg(&p.root).output().unwrap().status.success());
    let status = || json_of(&rueca(&p.store).args(["--json", "status"]).output().unwrap());
    let table = || String::from_utf8(rueca(&p.store).arg("status").output().unwrap().stdout).unwrap();
    let search = || {
        let out = rueca(&p.store)
            .arg("--root")
            .arg(&p.root)
            .args(["query", "search_symbols", r#"{"query": "issue invoice"}"#])
            .output()
            .unwrap();
        json_of(&out)["retrieval"].clone()
    };
    assert!(status()["roots"][0].get("vectors").is_none());
    assert_eq!(search(), json!({"mode": "lexical"}));

    // Interrupted at 25%.
    write_progress(&p.store, &record(&p.root, EmbedState::Interrupted)).unwrap();
    let st = status();
    let v = &st["roots"][0]["vectors"];
    assert_eq!((&v["preset"], &v["embedding"]["state"]), (&json!("qwen3-0.6b-q8"), &json!("interrupted")), "{st}");
    assert_eq!((&v["embedding"]["coverage"], &v["embedding"]["units"]["total"]), (&json!(0.25), &json!(1000)));
    assert!(table().contains("qwen3-0.6b-q8 25.0% interrupted"), "{}", table());
    assert_eq!(search(), json!({"mode": "lexical", "coverage": 0.25}));

    // Running, with an ETA: operators and agents both see it.
    let mut running = record(&p.root, EmbedState::Running);
    running.eta_s = Some(14_940);
    write_progress(&p.store, &running).unwrap();
    assert!(table().contains("qwen3-0.6b-q8 25.0% (ETA 4 h 09 min)"), "{}", table());
    let r = search();
    assert_eq!((&r["mode"], &r["coverage"]), (&json!("lexical"), &json!(0.25)));
    assert!(r["eta_s"].as_u64().is_some_and(|e| (14_900..=14_940).contains(&e)), "{r}");

    // Failed.
    let mut failed = record(&p.root, EmbedState::Failed);
    failed.error = Some("out of memory".into());
    write_progress(&p.store, &failed).unwrap();
    assert!(table().contains("qwen3-0.6b-q8 25.0% failed"), "{}", table());
    assert_eq!(status()["roots"][0]["vectors"]["embedding"]["error"], "out of memory");

    // Indexing without `--embed` forgets the pass.
    assert!(rueca(&p.store).arg("index").arg(&p.root).output().unwrap().status.success());
    assert!(read_progress(&p.store, &p.root.to_string_lossy()).is_none());
    assert!(status()["roots"][0].get("vectors").is_none());
    assert_eq!(search(), json!({"mode": "lexical"}));
}

fn models_dir() -> Option<PathBuf> {
    if std::env::var("RUECA_EMBED_TESTS").ok().as_deref() != Some("1") {
        eprintln!("skipped: set RUECA_EMBED_TESTS=1 with the qwen3-0.6b-q8 weights pulled");
        return None;
    }
    std::env::var_os("RUECA_MODEL_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/rueca/models")))
}

/// 12 files of 100 short functions: 1,200 units, five batches of 256.
fn big_project(root: &Path) {
    for f in 0..12 {
        let body: String = (0..100)
            .map(|i| format!("def handler_{f}_{i}(request):\n    return dispatch_{f}_{i}(request)\n\n"))
            .collect();
        write(root, &format!("pkg/mod_{f}.py"), &body);
    }
}

/// SIGINT during the pass, then the same command, then a one-file change:
/// the acceptance of RFC 0007 §18.9, PR A, with the real model on the CPU.
#[cfg(unix)]
#[test]
fn interrupted_embed_resumes_and_a_change_stays_hybrid() {
    let Some(models) = models_dir() else { return };
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap().join("proj");
    big_project(&root);
    let store = dir.path().join("store");
    let command = || {
        let mut c = std::process::Command::new(assert_cmd::cargo::cargo_bin("rueca"));
        c.arg("--store")
            .arg(&store)
            .env("RUECA_MODEL_DIR", &models)
            .env("RUECA_EMBED_BACKEND", "cpu")
            .env_remove("RUECA_EMBED_PRESET")
            .env_remove("RUECA_VECTOR_DIR")
            .env_remove("RUECA_EMBED_THREADS")
            .env_remove("RUECA_EMBED")
            .env_remove("RUECA_LOG")
            .args(["--json", "index"])
            .arg(&root)
            .arg("--embed")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        c
    };
    let progress = || read_progress(&store, &root.to_string_lossy());

    // Interrupt once the first batch is durable.
    let child = command().spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(300);
    while progress().is_none_or(|p| p.units.embedded == 0) {
        assert!(Instant::now() < deadline, "no batch within 5 minutes");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(std::process::Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap().success());
    let out = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "{err}");
    assert!(err.contains("embedding interrupted") && err.contains("run the same command to resume"), "{err}");
    let p = progress().unwrap();
    let saved = p.units.embedded;
    assert_eq!(p.state, EmbedState::Interrupted);
    assert!((256..1200).contains(&saved) && saved.is_multiple_of(256), "{saved}");
    assert_eq!((p.backend.as_str(), p.units.total), ("cpu", 1200));
    // Queries are lexical meanwhile and say how far the embed is.
    let search = |query: &str| {
        let out = rueca(&store)
            .env("RUECA_MODEL_DIR", &models)
            .arg("--root")
            .arg(&root)
            .args(["query", "search_symbols", &json!({"query": query}).to_string()])
            .output()
            .unwrap();
        json_of(&out)["retrieval"].clone()
    };
    let r = search("dispatch the request");
    assert_eq!(r["mode"], "lexical");
    assert!(r["coverage"].as_f64().is_some_and(|c| c > 0.0 && c < 1.0), "{r}");

    // The same command embeds only what is missing.
    let resumed = json_of(&command().output().unwrap());
    let v = &resumed["vectors"];
    assert_eq!((v["cached"].as_u64(), v["embedded"].as_u64()), (Some(saved), Some(1200 - saved)), "{v}");
    assert_eq!(progress().unwrap().state, EmbedState::Done);
    assert_eq!(search("dispatch the request")["mode"], "hybrid");

    // One file changes: the first publication keeps the other vectors.
    let body: String = (0..100).map(|i| format!("def handler_0_{i}(request):\n    return None\n\n")).collect();
    write(&root, "pkg/mod_0.py", &body);
    let edit = json_of(&command().output().unwrap());
    let v = &edit["vectors"];
    assert_eq!(
        (v["embedded"].as_u64(), v["kept"].as_u64(), v["publications"].as_u64()),
        (Some(100), Some(1100), Some(2))
    );
    let r = search("dispatch the request");
    assert_eq!(r["mode"], "hybrid");
    assert!(r.get("coverage").is_none(), "{r}");
}
