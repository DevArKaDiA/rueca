//! `rueca vectors`: the store's vector cache (RFC 0007 §5.5, §18.5).

use std::path::Path;
use std::time::Duration;

use clap::Subcommand;
use rueca_index::vectors::gc::{GcAction, GcOptions, gc};

/// `rueca vectors` actions.
#[derive(Subcommand, Debug)]
pub enum VectorsCommand {
    /// Delete the vector cache directories no snapshot uses: what a model
    /// switch leaves behind. A directory is kept while a segment in the
    /// store has its vectors or a vectors pass names it, and for the grace
    /// period after its last write. Under `RUECA_VECTOR_DIR`, which other
    /// stores may share, only directories named with --key are deleted.
    Gc {
        /// Delete only what nothing wrote to for this long: seconds, or a
        /// number with `s`, `m`, `h` or `d`. `0` deletes at once.
        #[arg(long, value_name = "DURATION", default_value = "24h", value_parser = parse_duration)]
        grace: Duration,
        /// Say what would be deleted and delete nothing.
        #[arg(long)]
        dry_run: bool,
        /// Delete this directory only: an embed key or the start of one
        /// (repeatable). Required under `RUECA_VECTOR_DIR`.
        #[arg(long, value_name = "EMBED_KEY")]
        key: Vec<String>,
    },
}

/// `90`, `90s`, `15m`, `24h`, `7d`.
fn parse_duration(text: &str) -> Result<Duration, String> {
    let t = text.trim();
    let (number, unit) = match t.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => t.split_at(i),
        None => (t, "s"),
    };
    let n: u64 = number.parse().map_err(|_| format!("`{text}`: expected a duration such as 90s, 15m, 24h or 7d"))?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => return Err(format!("`{text}`: unknown unit `{unit}` (use s, m, h or d)")),
    };
    n.checked_mul(secs).map(Duration::from_secs).ok_or_else(|| format!("`{text}` is too long"))
}

/// Runs `rueca vectors`.
pub fn run(store: &Path, cmd: &VectorsCommand, json_out: bool, pretty: bool) -> anyhow::Result<()> {
    let VectorsCommand::Gc { grace, dry_run, key } = cmd;
    let report = gc(store, &GcOptions { grace: *grace, dry_run: *dry_run, keys: key.clone() })?;
    if json_out {
        println!("{}", crate::render(&serde_json::to_value(&report)?, pretty));
        return Ok(());
    }
    println!(
        "vector cache: {}{}",
        report.root.display(),
        if report.shared { " (RUECA_VECTOR_DIR, shared)" } else { "" }
    );
    for d in &report.dirs {
        let what = match d.action {
            GcAction::Removed if report.dry_run => "would be removed".to_string(),
            GcAction::Removed => "removed".to_string(),
            GcAction::Referenced => "kept: in use".to_string(),
            GcAction::WithinGrace => {
                format!("kept: unused, written {} ago (grace {})", age(d.idle_s), age(grace.as_secs()))
            }
            GcAction::NotNamed => "kept: unused; a shared directory is only deleted by name (--key)".to_string(),
            GcAction::NotSelected => "kept: unused, not named".to_string(),
        };
        println!(
            "  {} {:>9}  {}{}",
            d.embed_key.get(..12).unwrap_or(&d.embed_key),
            crate::human_bytes(d.bytes),
            d.preset.as_ref().map_or_else(String::new, |p| format!("{p}: ")),
            what
        );
    }
    let verb = if report.dry_run { "would free" } else { "freed" };
    println!("{verb} {}", crate::human_bytes(report.freed_bytes));
    Ok(())
}

/// `90 s`, `15 min`, `24 h`, `7 d`.
fn age(secs: u64) -> String {
    match secs {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s if s < 172_800 => format!("{} h", s / 3600),
        s => format!("{} d", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (text, secs) in [("0", 0), ("90", 90), ("90s", 90), ("15m", 900), ("24h", 86_400), ("7d", 604_800)] {
            assert_eq!(parse_duration(text), Ok(Duration::from_secs(secs)), "{text}");
        }
        assert!(parse_duration("soon").unwrap_err().contains("expected a duration"));
        assert!(parse_duration("3w").unwrap_err().contains("unknown unit `w`"));
        assert_eq!(
            (age(45), age(900), age(86_400), age(604_800)),
            ("45 s".into(), "15 min".into(), "24 h".into(), "7 d".into())
        );
    }
}
