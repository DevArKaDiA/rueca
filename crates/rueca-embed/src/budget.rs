//! Thread budget and priority of embedding (RFC 0007 §18.3).
//!
//! - **Cores counted.** [`Cores::usable`] is the smaller of the performance
//!   cores (Apple silicon) or physical cores (elsewhere) and
//!   `std::thread::available_parallelism()`, which follows the CPU affinity
//!   mask and, on Linux, the cgroup CPU quota: a container limited to 4
//!   CPUs on a 64-core host counts 4.
//! - **Bulk threads** = `max(1, usable − reserve)`; the reserve depends on
//!   who embeds ([`Context`]). `RUECA_EMBED_THREADS` is used as given.
//! - **Query threads** = `min(4, usable)`; the query embedder runs on the
//!   CPU unless `RUECA_EMBED_QUERY_BACKEND=auto`.
//! - **Priority.** A bulk process lowers its own priority
//!   ([`lower_priority`]) before it loads the model, so a query thread that
//!   needs a core gets it even when the reserve is exhausted.
//!
//! | Variable | `[retrieval]` key | Default |
//! |---|---|---|
//! | `RUECA_EMBED_THREADS` | `threads` | `max(1, usable − reserve)` |
//! | `RUECA_EMBED_RESERVE_CORES` | `reserve_cores` | by [`Context`] |
//! | `RUECA_EMBED_QUERY_THREADS` | `query_threads` | `min(4, usable)` |
//! | `RUECA_EMBED_QUERY_BACKEND` | `query_backend` | `cpu` |
//! | `RUECA_EMBED_NICE` | `nice` | 10 (0 for `rueca embed`) |
//! | `RUECA_EMBED_BACKEND` | `backend` | `auto` |
//!
//! The environment wins over the file; a command-line argument wins over
//! both. Nothing here needs the `embeddings` feature.

use crate::config::RetrievalConfig;
use crate::error::{Error, Result};

/// Threads of bulk embedding, used as given.
pub const THREADS_ENV: &str = "RUECA_EMBED_THREADS";
/// Cores bulk embedding leaves free.
pub const RESERVE_ENV: &str = "RUECA_EMBED_RESERVE_CORES";
/// Threads of the query-time embedder.
pub const QUERY_THREADS_ENV: &str = "RUECA_EMBED_QUERY_THREADS";
/// Backend of the query-time embedder: `cpu` or `auto`.
pub const QUERY_BACKEND_ENV: &str = "RUECA_EMBED_QUERY_BACKEND";
/// Niceness added to a bulk embedding process; `0` disables.
pub const NICE_ENV: &str = "RUECA_EMBED_NICE";
/// Backend of bulk embedding: `auto` or `cpu`.
pub const BACKEND_ENV: &str = "RUECA_EMBED_BACKEND";

/// Default niceness added to a bulk embedding process.
pub const DEFAULT_NICE: i32 = 10;
/// Most threads the query-time embedder uses by default.
pub const DEFAULT_QUERY_THREADS: usize = 4;

/// Who embeds in bulk: it decides the default reserve and niceness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Context {
    /// `rueca index --embed` from a terminal.
    Index,
    /// Embedding started by `rueca mcp` (auto-index).
    Mcp,
    /// `rueca serve --role indexer`.
    ServeIndexer,
    /// `rueca serve --role all`: the API answers from the same machine.
    ServeAll,
    /// `rueca embed`, the batch and measurement tool.
    EmbedTool,
}

impl Context {
    /// Cores left free by default.
    #[must_use]
    pub fn reserve(self) -> usize {
        match self {
            Context::Index | Context::ServeIndexer => 1,
            Context::Mcp | Context::ServeAll => 2,
            Context::EmbedTool => 0,
        }
    }

    /// Niceness added by default: a measurement tool keeps its priority.
    #[must_use]
    pub fn nice(self) -> i32 {
        match self {
            Context::EmbedTool => 0,
            _ => DEFAULT_NICE,
        }
    }
}

/// The cores of this machine as embedding counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cores {
    /// Performance cores on Apple silicon, physical cores elsewhere.
    pub physical: usize,
    /// `std::thread::available_parallelism()`: the affinity mask and the
    /// cgroup CPU quota.
    pub available: usize,
}

impl Cores {
    /// The cores of this machine.
    #[must_use]
    pub fn detect() -> Cores {
        let available = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let physical = performance_cores().unwrap_or_else(num_cpus::get_physical);
        Cores { physical, available }
    }

    /// Cores embedding may use before any reserve: the smaller count, at
    /// least 1.
    #[must_use]
    pub fn usable(self) -> usize {
        self.physical.min(self.available).max(1)
    }
}

/// Threads of bulk embedding: `explicit` as given (the reserve is not
/// subtracted), else `max(1, usable − reserve)`.
#[must_use]
pub fn bulk_threads(usable: usize, reserve: usize, explicit: Option<usize>) -> usize {
    explicit.unwrap_or_else(|| usable.saturating_sub(reserve)).max(1)
}

/// Threads of the query-time embedder: `explicit`, else `min(4, usable)`.
#[must_use]
pub fn query_threads(usable: usize, explicit: Option<usize>) -> usize {
    explicit.unwrap_or_else(|| usable.min(DEFAULT_QUERY_THREADS)).max(1)
}

/// Where a model runs when the build has a GPU backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendChoice {
    /// The GPU backend of the build if it initializes, else the CPU.
    Auto,
    /// The CPU, in every build.
    #[default]
    Cpu,
}

impl BackendChoice {
    fn parse(name: &str, value: &str) -> Result<BackendChoice> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(BackendChoice::Auto),
            "cpu" => Ok(BackendChoice::Cpu),
            other => Err(Error::Invalid(format!("{name} = `{other}`: expected `cpu` or `auto`"))),
        }
    }

    /// Whether the model is kept off the GPU.
    #[must_use]
    pub fn cpu(self) -> bool {
        self == BackendChoice::Cpu
    }
}

/// The budget settings in effect: environment over `[retrieval]`; `None`
/// is "not set", resolved by [`Settings::bulk`] and [`Settings::query`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Settings {
    /// `RUECA_EMBED_THREADS` / `threads`.
    pub threads: Option<usize>,
    /// `RUECA_EMBED_RESERVE_CORES` / `reserve_cores`.
    pub reserve_cores: Option<usize>,
    /// `RUECA_EMBED_QUERY_THREADS` / `query_threads`.
    pub query_threads: Option<usize>,
    /// `RUECA_EMBED_QUERY_BACKEND` / `query_backend`.
    pub query_backend: Option<BackendChoice>,
    /// `RUECA_EMBED_NICE` / `nice`.
    pub nice: Option<i32>,
    /// `RUECA_EMBED_BACKEND` / `backend`.
    pub backend: Option<BackendChoice>,
}

/// What a bulk embedding run uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkBudget {
    /// Cores counted ([`Cores::usable`]).
    pub usable: usize,
    /// Cores left free (0 when the thread count was given).
    pub reserve: usize,
    /// Threads.
    pub threads: usize,
    /// Niceness added to the process; 0 leaves it alone.
    pub nice: i32,
    /// Keep the model off the GPU.
    pub cpu: bool,
    /// The thread count was given and exceeds `usable`.
    pub oversubscribed: bool,
}

/// What the query-time embedder uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryBudget {
    /// Threads.
    pub threads: usize,
    /// Keep the model off the GPU (the default).
    pub cpu: bool,
}

impl Settings {
    /// The settings from `get` (the environment) over `config`.
    ///
    /// # Errors
    ///
    /// A value that is not a number in range, or an unknown backend name.
    pub fn resolve(config: &RetrievalConfig, get: &dyn Fn(&str) -> Option<String>) -> Result<Settings> {
        let var = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let count = |k: &str, min: usize| -> Result<Option<usize>> {
            var(k)
                .map(|v| {
                    v.parse::<usize>()
                        .ok()
                        .filter(|n| *n >= min)
                        .ok_or_else(|| Error::Invalid(format!("{k} = `{v}`: expected an integer ≥ {min}")))
                })
                .transpose()
        };
        let backend = |k: &str, file: Option<&str>| -> Result<Option<BackendChoice>> {
            match (var(k), file) {
                (Some(v), _) => BackendChoice::parse(k, &v).map(Some),
                (None, Some(v)) => BackendChoice::parse(k, v).map(Some),
                (None, None) => Ok(None),
            }
        };
        let nice = match var(NICE_ENV) {
            Some(v) => Some(
                v.parse::<i32>()
                    .ok()
                    .filter(|n| (0..=19).contains(n))
                    .ok_or_else(|| Error::Invalid(format!("{NICE_ENV} = `{v}`: expected 0..=19")))?,
            ),
            None => config.nice,
        };
        if nice.is_some_and(|n| !(0..=19).contains(&n)) {
            return Err(Error::Invalid("[retrieval] nice: expected 0..=19".into()));
        }
        if config.threads == Some(0) || config.query_threads == Some(0) {
            return Err(Error::Invalid("[retrieval] threads and query_threads must be ≥ 1 when set".into()));
        }
        Ok(Settings {
            threads: count(THREADS_ENV, 1)?.or(config.threads),
            reserve_cores: count(RESERVE_ENV, 0)?.or(config.reserve_cores),
            query_threads: count(QUERY_THREADS_ENV, 1)?.or(config.query_threads),
            query_backend: backend(QUERY_BACKEND_ENV, config.query_backend.as_deref())?,
            nice,
            backend: backend(BACKEND_ENV, config.backend.as_deref())?,
        })
    }

    /// [`Settings::resolve`] from the process environment and
    /// `<store>/rueca.toml`.
    ///
    /// # Errors
    ///
    /// As [`Settings::resolve`], or an unreadable configuration file.
    pub fn load(store: &std::path::Path) -> Result<Settings> {
        Settings::resolve(&RetrievalConfig::load(store)?, &|k| std::env::var(k).ok())
    }

    /// The budget of a bulk run in `ctx` on `cores`; `arg_threads` is a
    /// command-line thread count, which wins over everything.
    #[must_use]
    pub fn bulk(&self, ctx: Context, cores: Cores, arg_threads: Option<usize>) -> BulkBudget {
        let usable = cores.usable();
        let explicit = arg_threads.filter(|t| *t > 0).or(self.threads);
        let reserve = if explicit.is_some() { 0 } else { self.reserve_cores.unwrap_or_else(|| ctx.reserve()) };
        let threads = bulk_threads(usable, reserve, explicit);
        BulkBudget {
            usable,
            reserve,
            threads,
            nice: self.nice.unwrap_or_else(|| ctx.nice()),
            cpu: self.backend.unwrap_or(BackendChoice::Auto).cpu(),
            oversubscribed: explicit.is_some() && threads > usable,
        }
    }

    /// The budget of the query-time embedder on `cores`.
    #[must_use]
    pub fn query(&self, cores: Cores) -> QueryBudget {
        QueryBudget {
            threads: query_threads(cores.usable(), self.query_threads),
            cpu: self.query_backend.unwrap_or_default().cpu(),
        }
    }

    /// Threads for the rest of indexing (extraction, resolution, the
    /// tantivy writer) where the reserve applies to it too (`rueca serve
    /// --role all`): `max(1, usable − reserve)`.
    #[must_use]
    pub fn indexing_threads(&self, ctx: Context, cores: Cores) -> usize {
        cores.usable().saturating_sub(self.reserve_cores.unwrap_or_else(|| ctx.reserve())).max(1)
    }
}

#[cfg(target_os = "macos")]
fn performance_cores() -> Option<usize> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is a NUL-terminated C string, `value` / `size`
    // describe a writable `c_int`, and no new value is set.
    let rc = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.physicalcpu".as_ptr(),
            (&raw mut value).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    usize::try_from(value).ok().filter(|&n| rc == 0 && n > 0)
}

#[cfg(not(target_os = "macos"))]
fn performance_cores() -> Option<usize> {
    None
}

/// Adds `nice` to this process's niceness (capped at 19), once per
/// process: later calls do nothing. Threads started afterwards inherit it.
/// Returns the niceness in effect, `None` when nothing was changed (`nice`
/// ≤ 0, an earlier call, or a platform without niceness).
///
/// Niceness, not a macOS QoS class: measured in `docs/decisions.md`
/// (2026-12-27), a background class moves the threads to the efficiency
/// cores and costs most of the throughput.
///
/// # Errors
///
/// The operating system refused the change.
pub fn lower_priority(nice: i32) -> std::io::Result<Option<i32>> {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if nice <= 0 || DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(None);
    }
    set_niceness(nice)
}

#[cfg(unix)]
fn set_niceness(add: i32) -> std::io::Result<Option<i32>> {
    // `getpriority` may legitimately return -1: errno tells an error apart.
    // SAFETY: plain libc calls on this process (`who` = 0); errno is
    // thread-local.
    let current = unsafe {
        *errno_location() = 0;
        let p = libc::getpriority(libc::PRIO_PROCESS, 0);
        if p == -1 && *errno_location() != 0 {
            return Err(std::io::Error::last_os_error());
        }
        p
    };
    let target = (current + add).min(19);
    // SAFETY: as above; raising one's own niceness needs no privilege.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, target) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Some(target))
}

#[cfg(all(unix, any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: returns the calling thread's errno slot.
    unsafe { libc::__error() }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: returns the calling thread's errno slot.
    unsafe { libc::__errno_location() }
}

#[cfg(not(unix))]
fn set_niceness(_add: i32) -> std::io::Result<Option<i32>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cores(physical: usize, available: usize) -> Cores {
        Cores { physical, available }
    }

    #[test]
    fn usable_is_the_smaller_count() {
        // An M4 Pro: 10 performance cores of 14.
        assert_eq!(cores(10, 14).usable(), 10);
        // A container limited to 4 CPUs on a 64-core host.
        assert_eq!(cores(64, 4).usable(), 4);
        // SMT: 8 physical cores, 16 logical.
        assert_eq!(cores(8, 16).usable(), 8);
        assert_eq!(cores(0, 0).usable(), 1);
    }

    /// The table of RFC 0007 §18.3 over injected core counts.
    #[test]
    fn budget_table() {
        let s = Settings::default();
        let threads = |ctx, physical, available| s.bulk(ctx, cores(physical, available), None).threads;
        // (context, reserve): 10 usable cores.
        for (ctx, reserve, expect) in [
            (Context::Index, 1, 9),
            (Context::Mcp, 2, 8),
            (Context::ServeIndexer, 1, 9),
            (Context::ServeAll, 2, 8),
            (Context::EmbedTool, 0, 10),
        ] {
            assert_eq!(ctx.reserve(), reserve, "{ctx:?}");
            assert_eq!(threads(ctx, 10, 14), expect, "{ctx:?}");
        }
        // A 4-CPU container quota on a 64-core host.
        assert_eq!(threads(Context::Index, 64, 4), 3);
        assert_eq!(threads(Context::ServeAll, 64, 4), 2);
        // Never below one thread.
        assert_eq!(threads(Context::ServeAll, 2, 2), 1);
        assert_eq!(threads(Context::ServeAll, 1, 1), 1);
        assert_eq!(threads(Context::Index, 1, 1), 1);
        // Niceness: 10 by default, the measurement tool keeps its priority.
        assert_eq!(s.bulk(Context::Index, cores(10, 14), None).nice, 10);
        assert_eq!(s.bulk(Context::EmbedTool, cores(10, 14), None).nice, 0);
        // Bulk uses the build's GPU by default.
        assert!(!s.bulk(Context::Index, cores(10, 14), None).cpu);
    }

    #[test]
    fn explicit_threads_ignore_the_reserve() {
        let s = Settings { threads: Some(12), ..Settings::default() };
        let b = s.bulk(Context::ServeAll, cores(10, 14), None);
        assert_eq!((b.threads, b.reserve, b.oversubscribed), (12, 0, true));
        let s = Settings { threads: Some(6), reserve_cores: Some(3), ..Settings::default() };
        let b = s.bulk(Context::Index, cores(10, 14), None);
        assert_eq!((b.threads, b.oversubscribed), (6, false));
        // A command-line count wins over the setting.
        assert_eq!(s.bulk(Context::Index, cores(10, 14), Some(2)).threads, 2);
        // A reserve override, no thread count.
        let s = Settings { reserve_cores: Some(4), ..Settings::default() };
        assert_eq!(s.bulk(Context::Index, cores(10, 14), None).threads, 6);
        assert_eq!(s.bulk(Context::EmbedTool, cores(10, 14), None).threads, 6);
        let s = Settings { reserve_cores: Some(0), ..Settings::default() };
        assert_eq!(s.bulk(Context::ServeAll, cores(10, 14), None).threads, 10);
    }

    #[test]
    fn query_budget() {
        let s = Settings::default();
        assert_eq!(s.query(cores(10, 14)), QueryBudget { threads: 4, cpu: true });
        assert_eq!(s.query(cores(64, 2)).threads, 2);
        assert_eq!(s.query(cores(1, 1)).threads, 1);
        let s = Settings { query_threads: Some(8), query_backend: Some(BackendChoice::Auto), ..Settings::default() };
        assert_eq!(s.query(cores(10, 14)), QueryBudget { threads: 8, cpu: false });
    }

    #[test]
    fn the_rest_of_indexing_keeps_the_reserve() {
        let s = Settings::default();
        assert_eq!(s.indexing_threads(Context::ServeAll, cores(10, 14)), 8);
        assert_eq!(s.indexing_threads(Context::ServeAll, cores(64, 4)), 2);
        assert_eq!(s.indexing_threads(Context::ServeAll, cores(2, 2)), 1);
        let s = Settings { reserve_cores: Some(4), ..Settings::default() };
        assert_eq!(s.indexing_threads(Context::ServeAll, cores(8, 8)), 4);
    }

    #[test]
    fn environment_over_file() {
        let file = RetrievalConfig {
            threads: Some(3),
            reserve_cores: Some(2),
            query_threads: Some(2),
            query_backend: Some("auto".into()),
            nice: Some(5),
            backend: Some("cpu".into()),
            ..RetrievalConfig::default()
        };
        let none = |_: &str| None;
        let s = Settings::resolve(&file, &none).unwrap();
        assert_eq!(
            s,
            Settings {
                threads: Some(3),
                reserve_cores: Some(2),
                query_threads: Some(2),
                query_backend: Some(BackendChoice::Auto),
                nice: Some(5),
                backend: Some(BackendChoice::Cpu),
            }
        );
        let env = |k: &str| {
            Some(
                match k {
                    THREADS_ENV => "7",
                    RESERVE_ENV => "0",
                    QUERY_THREADS_ENV => " 1 ",
                    QUERY_BACKEND_ENV => "CPU",
                    NICE_ENV => "0",
                    BACKEND_ENV => "auto",
                    _ => return None,
                }
                .to_string(),
            )
        };
        let s = Settings::resolve(&file, &env).unwrap();
        assert_eq!(
            s,
            Settings {
                threads: Some(7),
                reserve_cores: Some(0),
                query_threads: Some(1),
                query_backend: Some(BackendChoice::Cpu),
                nice: Some(0),
                backend: Some(BackendChoice::Auto),
            }
        );
        // Empty values are "not set".
        let empty = |_: &str| Some(String::new());
        assert_eq!(Settings::resolve(&RetrievalConfig::default(), &empty).unwrap(), Settings::default());
    }

    #[test]
    fn invalid_values_are_errors() {
        let d = RetrievalConfig::default();
        for (k, v) in [
            (THREADS_ENV, "0"),
            (THREADS_ENV, "many"),
            (RESERVE_ENV, "-1"),
            (QUERY_THREADS_ENV, "0"),
            (QUERY_BACKEND_ENV, "metal"),
            (BACKEND_ENV, "vulkan"),
            (NICE_ENV, "20"),
            (NICE_ENV, "-5"),
        ] {
            let env = move |name: &str| (name == k).then(|| v.to_string());
            let e = Settings::resolve(&d, &env).unwrap_err().to_string();
            assert!(e.contains(k), "{k}={v}: {e}");
        }
        let bad = RetrievalConfig { nice: Some(40), ..RetrievalConfig::default() };
        assert!(Settings::resolve(&bad, &|_| None).is_err());
        let bad = RetrievalConfig { threads: Some(0), ..RetrievalConfig::default() };
        assert!(Settings::resolve(&bad, &|_| None).is_err());
    }

    #[test]
    fn lowering_priority_is_a_no_op_at_zero() {
        assert_eq!(lower_priority(0).unwrap(), None);
        assert_eq!(lower_priority(-3).unwrap(), None);
    }
}
