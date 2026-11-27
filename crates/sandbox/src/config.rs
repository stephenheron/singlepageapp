//! Sandbox limits and knobs.

use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Resolves a hostname for sandbox `fetch`. The result is validated by the SSRF
/// guard and then pinned: the connection goes to exactly these addresses.
/// Injectable so tests can simulate DNS rebinding without real DNS.
pub trait DnsResolver: Send + Sync + 'static {
    fn lookup(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'static>>;
}

/// The system resolver (`getaddrinfo`, like `dns.lookup(host, { all: true })`).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemDns;

impl DnsResolver for SystemDns {
    fn lookup(
        &self,
        host: &str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'static>> {
        let host = host.to_owned();
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host.as_str(), port)).await?;
            let mut out: Vec<IpAddr> = Vec::new();
            for a in addrs {
                if !out.contains(&a.ip()) {
                    out.push(a.ip());
                }
            }
            Ok(out)
        })
    }
}

#[derive(Clone)]
pub struct SandboxConfig {
    /// QuickJS heap limit per context (64 MB).
    pub memory_limit: usize,
    /// WebAssembly memory per context (128 MiB): linear memory (its current
    /// size, summed over every memory), table elements (8 bytes each) and
    /// module code (each module's size once, plus once per store it is
    /// instantiated in). It lives outside the QuickJS heap, so this is on top
    /// of `memory_limit`. A memory maps address space up to its maximum
    /// (at most this) but only its current size is resident, which this
    /// bounds; a dropped instance's memory is unmapped when it is collected,
    /// which the binding sees to as use grows. Growing past it fails cleanly (`memory.grow`
    /// returns -1; constructors and instantiation throw a `RangeError`).
    /// At most 1 GiB.
    pub wasm_memory_limit: usize,
    /// QuickJS stack limit per context. quickjs-ng (release build) uses ~1 KB
    /// of C stack per JS call, so the 4 MB default allows ~4000 nested calls.
    /// Debug builds compile QuickJS at -O0 and get ~1/9 of that depth.
    pub max_stack: usize,
    /// Native stack of each context's worker thread. Must comfortably exceed
    /// `max_stack` plus host-call frames; only touched pages are committed.
    pub worker_stack: usize,
    /// Contexts per (site, file) (8). Further calls wait for one to free up.
    pub max_contexts_per_handler: usize,
    /// Contexts (= worker threads) across all sites. At the cap, the least
    /// recently used idle context anywhere is evicted; if none is idle, calls wait.
    pub max_contexts_total: usize,
    /// How long a context may sit idle before it is shut down (5 min), freeing
    /// its thread and heap. `None` keeps idle contexts until evicted under
    /// `max_contexts_total`. Expiry is checked by one reaper thread per
    /// [`Sandbox`](crate::Sandbox), with a granularity of `idle_ttl / 8` (at
    /// most 1 s), so a context may outlive its TTL by that much.
    pub idle_ttl: Option<Duration>,
    /// Per outbound request, all redirect hops included (55 s).
    pub fetch_timeout: Duration,
    /// Response body cap (5 MB).
    pub fetch_max_body: usize,
    /// Redirects followed before "too many redirects" (5).
    pub fetch_max_redirects: usize,
    /// How long async work that outlives a call (an un-awaited fetch) may keep
    /// its context past the call's deadline (1 s). After that it is abandoned
    /// and the context retired.
    pub late_job_grace: Duration,
    /// `SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS`: `host:port` entries the SSRF guard
    /// lets through. Test-only; never set in production.
    pub unsafe_test_fetch_hosts: Vec<String>,
    /// DNS for sandbox fetch.
    pub dns: Arc<dyn DnsResolver>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            memory_limit: 64 * 1024 * 1024,
            wasm_memory_limit: 128 * 1024 * 1024,
            max_stack: 4 * 1024 * 1024,
            worker_stack: 8 * 1024 * 1024,
            max_contexts_per_handler: 8,
            max_contexts_total: 256,
            idle_ttl: Some(Duration::from_secs(5 * 60)),
            fetch_timeout: Duration::from_secs(55),
            fetch_max_body: 5 * 1024 * 1024,
            fetch_max_redirects: 5,
            late_job_grace: Duration::from_secs(1),
            unsafe_test_fetch_hosts: Vec::new(),
            dns: Arc::new(SystemDns),
        }
    }
}

impl SandboxConfig {
    /// Parse a `SINGLEPAGE_UNSAFE_TEST_FETCH_HOSTS` value (comma-separated
    /// `host:port`, blanks ignored).
    pub fn parse_test_fetch_hosts(value: &str) -> Vec<String> {
        value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }
}
