//! `rueca models`: the model catalogue and the weights cache (RFC 0007
//! §4.4, §18.5).

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use rueca_embed::{CacheState, Catalogue, ModelCache, Preset, RetrievalConfig};
use serde_json::{Value, json};

/// `rueca models` actions.
#[derive(Subcommand, Debug)]
pub enum ModelsCommand {
    /// List the catalogue: every preset and custom model with its role,
    /// tier, measured CPU rate, status and what the cache holds.
    List,
    /// Download a model's weights and verify their sha256 (the only
    /// command that downloads weights).
    Pull {
        /// Preset or custom model (default: `RUECA_EMBED_MODEL`, else
        /// `RUECA_EMBED_PRESET`, else `[retrieval] preset` of
        /// `<store>/rueca.toml`, else `qwen3-0.6b-q8`).
        preset: Option<String>,
    },
    /// Register a local file as a model's weights: its sha256 must be the
    /// pinned one. For a file made or fetched offline, or a preset whose
    /// download is not published.
    Import {
        /// Preset or custom model.
        preset: String,
        /// The GGUF file.
        path: PathBuf,
    },
    /// Delete a model's weights from the cache.
    Rm {
        /// Preset or custom model.
        preset: String,
    },
    /// Print where a model's weights file lives.
    Path {
        /// Preset or custom model.
        preset: String,
    },
}

/// Runs `rueca models`.
pub fn run(store: &Path, cmd: &ModelsCommand, json_out: bool, pretty: bool) -> anyhow::Result<()> {
    let cache = ModelCache::for_store(store);
    let catalogue = rueca_embed::catalogue()?;
    match cmd {
        ModelsCommand::List => {
            list(&cache, catalogue, json_out, pretty);
            Ok(())
        }
        ModelsCommand::Pull { preset } => {
            let config = RetrievalConfig::load(store)?;
            let env = rueca_embed::registry::env_preset()?;
            pull(&cache, catalogue.get(config.preset_or_default(preset.as_deref().or(env.as_deref())))?)
        }
        ModelsCommand::Import { preset, path } => {
            let p = catalogue.get(preset)?;
            let dest = cache.import(p, path)?;
            println!("{} sha256 {} verified: {}", p.name, p.weights.sha256, dest.display());
            Ok(())
        }
        ModelsCommand::Rm { preset } => {
            let p = catalogue.get(preset)?;
            let removed = cache.remove(p)?;
            println!("{} {}", if removed { "removed" } else { "nothing to remove for" }, cache.preset_dir(p).display());
            Ok(())
        }
        ModelsCommand::Path { preset } => {
            println!("{}", cache.weights_path(catalogue.get(preset)?).display());
            Ok(())
        }
    }
}

fn state_str(s: CacheState) -> &'static str {
    match s {
        CacheState::Missing => "-",
        CacheState::Unverified => "unverified",
        CacheState::Verified => "verified",
    }
}

fn row(p: &Preset, state: CacheState) -> Value {
    json!({
        "preset": p.name,
        "role": p.role.as_str(),
        "tier": p.tier.as_str(),
        "cpu_tokens_per_s": p.cpu_tokens_per_s,
        "status": p.status.as_str(),
        "cache": state,
        "model": p.model,
        "quantization": p.quantization,
        "dims": p.dims,
        "context": p.context,
        "pooling": p.pooling.as_str(),
        "bytes": p.weights.bytes,
        "license": p.license,
        "note": p.note,
    })
}

/// The provider presets RFC 0007 §3.5 lists (any other model of these
/// providers works by name): no weights, opt-in behind `allow_remote`.
fn remote_rows() -> Vec<Value> {
    rueca_embed::provider::LISTED
        .iter()
        .filter_map(|(name, role)| {
            let spec = rueca_embed::provider::RemoteSpec::parse(name).ok()??;
            Some(json!({
                "preset": name,
                "role": role.as_str(),
                "tier": "unmeasured",
                "key_env": spec.provider.key_env(),
                "sends": spec.sends(),
            }))
        })
        .collect()
}

fn list(cache: &ModelCache, catalogue: &Catalogue, json_out: bool, pretty: bool) {
    let presets = cache.list(catalogue);
    let broken = catalogue.broken();
    if json_out {
        let rows: Vec<Value> = presets.iter().map(|(p, s)| row(p, *s)).collect();
        let mut out = json!({ "models_dir": cache.root(), "presets": rows, "remote": remote_rows() });
        if !broken.is_empty() {
            out["unusable"] = broken.iter().map(|(name, why)| json!({ "preset": name, "error": why })).collect();
        }
        println!("{}", crate::render(&out, pretty));
        return;
    }
    let width = presets.iter().map(|(p, _)| p.name.len()).max().unwrap_or(6).max(6);
    println!(
        "{:<width$} {:<8} {:<10} {:>9} {:<11} {:<10} {:<7} {:>5} {:>9}  NOTE",
        "PRESET", "ROLE", "TIER", "CPU TOK/S", "STATUS", "CACHE", "QUANT", "DIMS", "SIZE"
    );
    for (p, s) in &presets {
        // A custom entry may not know its width or size until it is pulled.
        let unknown = |n: u64, text: String| if n == 0 { "?".to_string() } else { text };
        println!(
            "{:<width$} {:<8} {:<10} {:>9} {:<11} {:<10} {:<7} {:>5} {:>9}  {}",
            p.name,
            p.role.as_str(),
            p.tier.as_str(),
            p.cpu_tokens_per_s.map_or_else(|| "-".to_string(), |r| crate::progress::thousands(u64::from(r))),
            p.status.as_str(),
            state_str(*s),
            p.quantization,
            unknown(p.dims as u64, p.dims.to_string()),
            unknown(p.weights.bytes, crate::human_bytes(p.weights.bytes)),
            p.note
        );
    }
    for (name, why) in &broken {
        println!("{name}: unusable: {why}");
    }
    println!(
        "provider presets (no weights; opt-in: they need `[retrieval] allow_remote = true`, and the query goes to the provider too):"
    );
    for r in remote_rows() {
        println!(
            "  {:<38} {:<8} key: {}",
            r["preset"].as_str().unwrap_or_default(),
            r["role"].as_str().unwrap_or_default(),
            r["key_env"].as_str().unwrap_or_default()
        );
    }
    println!("models directory: {}", cache.root().display());
    println!("CPU TOK/S: measured on one machine (docs/decisions.md); only the `default` tier has quality gates");
}

fn pull(cache: &ModelCache, p: &Preset) -> anyhow::Result<()> {
    let w = p.pullable()?;
    let size = if w.bytes == 0 { "size not declared".to_string() } else { crate::human_bytes(w.bytes) };
    eprintln!("pulling {} ({size}) from {}", p.name, w.url);
    let tty = std::io::stderr().is_terminal();
    let mut last = 0_u64;
    let mut progress = |done: u64, total: u64| {
        let pct = done * 100 / total.max(1);
        if tty && total > 0 && pct != last {
            eprint!("\r{pct:>3}%");
            last = pct;
        }
    };
    let path = cache.pull(p, &mut progress)?;
    if tty {
        eprintln!();
    }
    println!("{} sha256 {} verified: {}", p.name, w.sha256, path.display());
    Ok(())
}
