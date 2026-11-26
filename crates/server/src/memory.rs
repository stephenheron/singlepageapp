//! Sizing the sandbox's global context cap from the memory available at startup.
//!
//! On Linux the limit is the smaller of the container's cgroup memory limit
//! (v2, else v1) and physical RAM (`MemTotal`); elsewhere it is unknown. The
//! parsers take file contents so they are testable on any platform.

use std::fmt;

/// Estimated memory per sandbox context, for sizing the cap. A heuristic: an
/// idle context is ~1.2 MiB, a busy one can grow to its 64 MiB heap limit; at
/// any moment most contexts are idle, so 16 MiB leaves headroom for a share of
/// them being busy without starving a small host of contexts.
pub const CONTEXT_MEMORY_ESTIMATE: u64 = 16 * 1024 * 1024;

/// The cap never goes below one handler's pool (`max_contexts_per_handler`)...
pub const MIN_CONTEXTS: usize = 8;
/// ...nor above the sandbox's default, unless overridden.
pub const MAX_DERIVED_CONTEXTS: usize = 256;

/// cgroup v1 reports "no limit" as a huge value (`LONG_MAX` rounded down to a
/// page, 9223372036854771712); anything at or above 2^62 is treated as that.
const CGROUP_V1_UNLIMITED: u64 = 1 << 62;

/// Parse cgroup v2 `memory.max`: a byte count, or `max` for unlimited.
/// `Some(None)` is "unlimited", `None` is unparseable.
pub fn parse_cgroup_v2_max(contents: &str) -> Option<Option<u64>> {
    match contents.trim() {
        "max" => Some(None),
        s => parse_digits(s).map(Some),
    }
}

/// Parse cgroup v1 `memory.limit_in_bytes`. `Some(None)` is "unlimited".
pub fn parse_cgroup_v1_limit(contents: &str) -> Option<Option<u64>> {
    let n = parse_digits(contents.trim())?;
    Some((n < CGROUP_V1_UNLIMITED).then_some(n))
}

/// `MemTotal` from `/proc/meminfo`, in bytes.
pub fn parse_meminfo_total(contents: &str) -> Option<u64> {
    let line = contents.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let mut parts = line.split_whitespace();
    let n = parse_digits(parts.next()?)?;
    match parts.next() {
        Some("kB") => n.checked_mul(1024),
        None => Some(n),
        Some(_) => None,
    }
}

fn parse_digits(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Combine what could be read: the cgroup v2 limit, else v1 (`None` = file
/// missing or unparseable, `Some(None)` = unlimited), and physical RAM.
pub fn memory_limit(
    cgroup_v2: Option<Option<u64>>,
    cgroup_v1: Option<Option<u64>>,
    mem_total: Option<u64>,
) -> Option<u64> {
    let cgroup = cgroup_v2.or(cgroup_v1).flatten();
    match (cgroup, mem_total) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The memory this process may use, or `None` if unknown (non-Linux, or
/// nothing readable).
pub fn detect_memory_bytes() -> Option<u64> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let read = |p: &str| std::fs::read_to_string(p).ok();
    memory_limit(
        read("/sys/fs/cgroup/memory.max").and_then(|s| parse_cgroup_v2_max(&s)),
        read("/sys/fs/cgroup/memory/memory.limit_in_bytes").and_then(|s| parse_cgroup_v1_limit(&s)),
        read("/proc/meminfo").and_then(|s| parse_meminfo_total(&s)),
    )
}

/// Half the memory, divided by [`CONTEXT_MEMORY_ESTIMATE`], clamped to
/// [`MIN_CONTEXTS`]..=[`MAX_DERIVED_CONTEXTS`].
pub fn derive_max_contexts(memory_bytes: u64) -> usize {
    let n = (memory_bytes / 2) / CONTEXT_MEMORY_ESTIMATE;
    usize::try_from(n)
        .unwrap_or(usize::MAX)
        .clamp(MIN_CONTEXTS, MAX_DERIVED_CONTEXTS)
}

/// Where the context cap came from, for the startup log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextCapSource {
    /// `SINGLEPAGE_MAX_CONTEXTS`.
    Env,
    /// Derived from this many bytes of memory.
    Memory(u64),
    /// Memory unknown: the sandbox default.
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextCap {
    pub value: usize,
    pub source: ContextCapSource,
}

impl ContextCap {
    /// An override wins; otherwise derive from the memory, if known.
    pub fn resolve(env_override: Option<usize>, memory_bytes: Option<u64>) -> ContextCap {
        match (env_override, memory_bytes) {
            (Some(value), _) => ContextCap {
                value,
                source: ContextCapSource::Env,
            },
            (None, Some(bytes)) => ContextCap {
                value: derive_max_contexts(bytes),
                source: ContextCapSource::Memory(bytes),
            },
            (None, None) => ContextCap {
                value: MAX_DERIVED_CONTEXTS,
                source: ContextCapSource::Default,
            },
        }
    }
}

impl fmt::Display for ContextCap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Sandbox context cap: {} (", self.value)?;
        match self.source {
            ContextCapSource::Env => f.write_str("SINGLEPAGE_MAX_CONTEXTS override)"),
            ContextCapSource::Memory(b) => {
                write!(f, "derived from {} MiB of memory)", b / (1024 * 1024))
            }
            ContextCapSource::Default => f.write_str("default; memory limit unknown)"),
        }
    }
}

/// Parse `SINGLEPAGE_MAX_CONTEXTS`: ASCII digits only, at least 1. No sign,
/// whitespace, exponent or fraction.
pub fn parse_max_contexts(raw: &str) -> Option<usize> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<usize>().ok().filter(|&n| n >= 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    #[test]
    fn cgroup_v2() {
        assert_eq!(parse_cgroup_v2_max("max\n"), Some(None));
        assert_eq!(parse_cgroup_v2_max("1073741824\n"), Some(Some(GIB)));
        assert_eq!(parse_cgroup_v2_max(""), None);
        assert_eq!(parse_cgroup_v2_max("lots"), None);
        assert_eq!(parse_cgroup_v2_max("-1"), None);
    }

    #[test]
    fn cgroup_v1() {
        assert_eq!(parse_cgroup_v1_limit("536870912\n"), Some(Some(512 * MIB)));
        assert_eq!(parse_cgroup_v1_limit("9223372036854771712\n"), Some(None));
        assert_eq!(parse_cgroup_v1_limit("18446744073709551615"), Some(None));
        assert_eq!(parse_cgroup_v1_limit("max"), None);
        assert_eq!(parse_cgroup_v1_limit(""), None);
    }

    #[test]
    fn meminfo() {
        let s = "MemTotal:        2048000 kB\nMemFree:          100000 kB\n";
        assert_eq!(parse_meminfo_total(s), Some(2_048_000 * 1024));
        assert_eq!(
            parse_meminfo_total("MemFree: 1 kB\nMemTotal: 4 kB\n"),
            Some(4096)
        );
        assert_eq!(parse_meminfo_total("MemFree: 1 kB\n"), None);
        assert_eq!(parse_meminfo_total("MemTotal: lots kB\n"), None);
        assert_eq!(parse_meminfo_total("MemTotal: 5 MB\n"), None);
        assert_eq!(parse_meminfo_total(""), None);
    }

    #[test]
    fn combining_sources() {
        // Missing files.
        assert_eq!(memory_limit(None, None, None), None);
        assert_eq!(memory_limit(None, None, Some(8 * GIB)), Some(8 * GIB));
        // Smaller of cgroup and RAM.
        assert_eq!(
            memory_limit(Some(Some(GIB)), None, Some(8 * GIB)),
            Some(GIB)
        );
        assert_eq!(
            memory_limit(Some(Some(64 * GIB)), None, Some(8 * GIB)),
            Some(8 * GIB)
        );
        // Unlimited cgroup falls back to RAM.
        assert_eq!(memory_limit(Some(None), None, Some(2 * GIB)), Some(2 * GIB));
        assert_eq!(memory_limit(None, Some(None), Some(2 * GIB)), Some(2 * GIB));
        // v1 only when v2 is absent; cgroup alone if RAM unreadable.
        assert_eq!(memory_limit(None, Some(Some(GIB)), None), Some(GIB));
        assert_eq!(
            memory_limit(Some(Some(2 * GIB)), Some(Some(GIB)), None),
            Some(2 * GIB)
        );
        assert_eq!(memory_limit(Some(None), None, None), None);
    }

    #[test]
    fn formula_and_clamps() {
        assert_eq!(derive_max_contexts(GIB), 32);
        assert_eq!(derive_max_contexts(2 * GIB), 64);
        assert_eq!(derive_max_contexts(4 * GIB), 128);
        assert_eq!(derive_max_contexts(8 * GIB), 256);
        assert_eq!(derive_max_contexts(64 * GIB), 256);
        assert_eq!(derive_max_contexts(u64::MAX), 256);
        assert_eq!(derive_max_contexts(128 * MIB), 8);
        assert_eq!(derive_max_contexts(0), 8);
    }

    #[test]
    fn resolve_and_log_line() {
        let c = ContextCap::resolve(Some(1000), Some(GIB));
        assert_eq!(c.value, 1000);
        assert_eq!(
            c.to_string(),
            "Sandbox context cap: 1000 (SINGLEPAGE_MAX_CONTEXTS override)"
        );
        let c = ContextCap::resolve(None, Some(GIB));
        assert_eq!(c.value, 32);
        assert_eq!(
            c.to_string(),
            "Sandbox context cap: 32 (derived from 1024 MiB of memory)"
        );
        let c = ContextCap::resolve(None, None);
        assert_eq!(c.value, 256);
        assert_eq!(
            c.to_string(),
            "Sandbox context cap: 256 (default; memory limit unknown)"
        );
    }

    #[test]
    fn override_parsing() {
        assert_eq!(parse_max_contexts("1"), Some(1));
        assert_eq!(parse_max_contexts("512"), Some(512));
        for bad in [
            "",
            "0",
            "00",
            "-1",
            "+5",
            " 5",
            "5 ",
            "1.5",
            "1e3",
            "0x10",
            "abc",
            "99999999999999999999999",
        ] {
            assert_eq!(parse_max_contexts(bad), None, "{bad:?}");
        }
    }
}
