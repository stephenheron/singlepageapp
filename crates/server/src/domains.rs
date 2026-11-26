//! Custom domains (`src/domains.ts`): map a real hostname (`shop.example.com`)
//! onto a site, alongside its `<site>.<BASE_DOMAIN>` subdomain.
//!
//! Lifecycle: an admin attaches a domain (`pending`); the server resolves it
//! and flips it to `active` once every A/AAAA answer is one of this server's
//! IPs. Only active domains route or pass the TLS `ask` gate, so Caddy never
//! attempts ACME for a domain that doesn't point here yet. Pending domains are
//! re-checked by a background sweep; an active domain is never demoted by a
//! check (a transient DNS failure must not take a live site offline).
//!
//! Storage: each site's list is the JSON array under `custom_domains` in its
//! backend-only meta table, in exactly the TS shape (so records written by the
//! Bun server load unchanged). The meta table is the source of truth; every
//! operation reads it, as the TS does. In memory there are only indexes, built
//! eagerly at startup and updated by each change: hostname → owning site for
//! every attached domain (conflict checks, the sweep), and the routing view
//! (active hostname → site, site → active primary), so request routing never
//! touches SQLite.
//!
//! DNS: [`HickoryResolver`] (see its docs for why not the system resolver).
//! `SINGLEPAGE_UNSAFE_TEST_DNS` puts a static map in front of it for tests.

use std::collections::HashMap;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock};

use axum::http::StatusCode;
use serde::{Deserialize, Serialize};

use crate::kv::{self, KvError, Storage};
use crate::state::AppState;

const META_KEY: &str = "custom_domains";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DomainStatus {
    Pending,
    Active,
}

/// The result of the most recent DNS check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCheck {
    pub at: i64,
    pub ips: Vec<String>,
    pub error: Option<String>,
}

/// One attached domain (`DomainRecord`); fields in the TS order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainRecord {
    pub domain: String,
    pub status: DomainStatus,
    /// Canonical host: once active, other hosts of the site 301 here (page loads only).
    pub primary: bool,
    #[serde(rename = "addedAt")]
    pub added_at: i64,
    #[serde(rename = "verifiedAt")]
    pub verified_at: Option<i64>,
    #[serde(rename = "lastCheck")]
    pub last_check: Option<LastCheck>,
}

/// `CheckResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckResult {
    pub ok: bool,
    pub ips: Vec<String>,
    pub expected: Vec<String>,
    pub error: Option<String>,
}

/// `DomainError`: an API-facing failure with its status.
#[derive(Debug)]
pub enum DomainError {
    Api(StatusCode, String),
    Storage(KvError),
}

impl From<KvError> for DomainError {
    fn from(e: KvError) -> Self {
        DomainError::Storage(e)
    }
}

impl std::fmt::Display for DomainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DomainError::Api(_, m) => f.write_str(m),
            DomainError::Storage(e) => write!(f, "{e}"),
        }
    }
}

fn not_attached(domain: &str) -> DomainError {
    DomainError::Api(
        StatusCode::NOT_FOUND,
        format!("{domain} is not attached to this site"),
    )
}

// --- normalisation -------------------------------------------------------------


/// `/^(?!-)[a-z0-9-]{1,63}(?<!-)$/`
fn is_label(l: &str) -> bool {
    (1..=63).contains(&l.len())
        && l.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !l.starts_with('-')
        && !l.ends_with('-')
}

/// `normalizeDomain`: canonicalise a user-supplied domain (`input` is already
/// `String(input ?? "")`), or the error message. Accepts a bare hostname,
/// case- and trailing-dot-insensitive; rejects schemes, ports, paths, IPs,
/// single labels, numeric TLDs, and anything under `BASE_DOMAIN` or
/// `.localhost` (served as subdomains already).
pub fn normalize_domain(input: &str, base_domain: &str) -> Result<String, String> {
    let lower = input.trim().to_lowercase();
    let d = lower.strip_suffix('.').unwrap_or(&lower);
    if d.is_empty() {
        return Err("a 'domain' is required".into());
    }
    if d.chars()
        .any(|c| matches!(c, '/' | ':' | '@' | '?' | '#') || c.is_whitespace())
    {
        return Err("give a bare hostname (no scheme, port, or path)".into());
    }
    if d.parse::<std::net::Ipv4Addr>().is_ok() {
        return Err("IP addresses can't be custom domains".into());
    }
    if d.encode_utf16().count() > 253 {
        return Err("domain is too long".into());
    }
    let labels: Vec<&str> = d.split('.').collect();
    let invalid = || format!("\"{d}\" is not a valid hostname");
    if labels.len() < 2 || !labels.iter().all(|l| is_label(l)) {
        return Err(invalid());
    }
    if labels
        .last()
        .is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(invalid());
    }
    let base = base_domain.to_lowercase();
    if d == base || d.ends_with(&format!(".{base}")) {
        return Err(format!(
            "{base} and its subdomains are managed by single-page itself"
        ));
    }
    if d == "localhost" || d.ends_with(".localhost") {
        return Err("localhost names can't be custom domains".into());
    }
    Ok(d.to_owned())
}

// --- DNS ---------------------------------------------------------------------

/// A hostname's addresses, or a failed lookup's message.
pub type DnsResult = Result<Vec<IpAddr>, String>;
pub type DnsFuture<'a> = Pin<Box<dyn Future<Output = DnsResult> + Send + 'a>>;

/// A hostname's A + AAAA addresses (`[]` when it has none). An error is a
/// lookup that failed, as opposed to "no records".
pub trait Resolve: Send + Sync {
    fn lookup<'a>(&'a self, hostname: &'a str) -> DnsFuture<'a>;
}

/// Real DNS, like `resolve4` + `resolve6` (c-ares) in the TS: the configured
/// nameservers (`/etc/resolv.conf`), queried directly (no hosts file, no search
/// domains), CNAME chains followed, and no answer caching, so a fresh `verify`
/// sees fresh records. NXDOMAIN and NODATA are "no records" (`[]`); SERVFAIL,
/// REFUSED, timeouts etc. fail the lookup, and as with `Promise.all` either
/// family failing fails the whole lookup, even if the other answered.
///
/// Why hickory rather than the system resolver (`getaddrinfo`): getaddrinfo
/// consults `/etc/hosts`, applies search domains, and reports SERVFAIL and
/// NXDOMAIN alike (`EAI_NONAME` / `EAI_AGAIN` vary by libc), so it can neither
/// match `resolve4` nor tell "not pointed here yet" from "DNS is broken". It
/// also blocks a thread per lookup.
pub struct HickoryResolver {
    inner: OnceLock<Result<hickory_resolver::TokioResolver, String>>,
}

impl Default for HickoryResolver {
    fn default() -> Self {
        HickoryResolver {
            inner: OnceLock::new(),
        }
    }
}

impl HickoryResolver {
    fn resolver(&self) -> Result<&hickory_resolver::TokioResolver, String> {
        self.inner
            .get_or_init(|| {
                let mut b = hickory_resolver::TokioResolver::builder_tokio()
                    .map_err(|e| format!("reading the system DNS configuration: {e}"))?;
                let o = b.options_mut();
                o.use_hosts_file = hickory_resolver::config::ResolveHosts::Never;
                o.cache_size = 0;
                o.positive_max_ttl = Some(std::time::Duration::ZERO);
                o.negative_max_ttl = Some(std::time::Duration::ZERO);
                b.build()
                    .map_err(|e| format!("building the DNS resolver: {e}"))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn resolve(&self, hostname: &str) -> DnsResult {
        let r = self.resolver()?;
        // Fully qualified: no search-domain expansion.
        let fqdn = if hostname.ends_with('.') {
            hostname.to_owned()
        } else {
            format!("{hostname}.")
        };
        let (v4, v6) = tokio::join!(r.ipv4_lookup(fqdn.as_str()), r.ipv6_lookup(fqdn.as_str()));
        let addrs =
            |res: Result<hickory_resolver::lookup::Lookup, hickory_resolver::net::NetError>| {
                match res {
                    Ok(l) => Ok(l
                        .answers()
                        .iter()
                        .filter_map(|rec| match &rec.data {
                            hickory_resolver::proto::rr::RData::A(a) => Some(IpAddr::V4(a.0)),
                            hickory_resolver::proto::rr::RData::AAAA(a) => Some(IpAddr::V6(a.0)),
                            _ => None,
                        })
                        .collect::<Vec<_>>()),
                    Err(e) if e.is_no_records_found() => Ok(Vec::new()),
                    Err(e) => Err(e.to_string()),
                }
            };
        let mut ips = addrs(v4)?;
        ips.extend(addrs(v6)?);
        Ok(ips)
    }
}

impl Resolve for HickoryResolver {
    fn lookup<'a>(&'a self, hostname: &'a str) -> DnsFuture<'a> {
        Box::pin(self.resolve(hostname))
    }
}

/// TEST SUPPORT (`SINGLEPAGE_UNSAFE_TEST_DNS`): hosts in `map` resolve to
/// exactly the listed addresses; everything else goes to `inner`.
pub struct StaticDns<R> {
    pub map: HashMap<String, Vec<IpAddr>>,
    pub inner: R,
}

impl<R: Resolve> Resolve for StaticDns<R> {
    fn lookup<'a>(&'a self, hostname: &'a str) -> DnsFuture<'a> {
        let lower = hostname.to_lowercase();
        let key = lower.strip_suffix('.').unwrap_or(&lower);
        match self.map.get(key) {
            Some(ips) => {
                let ips = ips.clone();
                Box::pin(async move { Ok(ips) })
            }
            None => self.inner.lookup(hostname),
        }
    }
}

// --- the index -----------------------------------------------------------------

#[derive(Debug, Default)]
struct Routes {
    /// Active hostname → site (`activeCache`).
    active: HashMap<String, String>,
    /// Site → its active primary hostname (`primaryCache`).
    primary: HashMap<String, String>,
}

/// The custom-domain state shared by routing, the API and the sweep.
pub struct DomainIndex {
    /// Hostname → owning site, every attached domain (`index`). Its lock also
    /// serialises each read-modify-write of a site's records.
    owners: Mutex<HashMap<String, String>>,
    routes: RwLock<Routes>,
    resolver: Box<dyn Resolve>,
    base_domain: String,
    public_ips: Vec<IpAddr>,
}

fn read_records(storage: &Storage, site: &str) -> Result<Vec<DomainRecord>, KvError> {
    let Some(raw) = storage.meta_get(site, META_KEY)? else {
        return Ok(Vec::new());
    };
    Ok(parse_records(site, &raw))
}

/// `readRecords`: a JSON array of records; anything else is no records. A
/// record that doesn't have the expected shape is skipped (and reported).
pub fn parse_records(site: &str, raw: &str) -> Vec<DomainRecord> {
    if raw.is_empty() {
        return Vec::new();
    }
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|v| match serde_json::from_value::<DomainRecord>(v) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("[domains] {site}: skipping an unreadable domain record: {e}");
                None
            }
        })
        .collect()
}

fn write_records(storage: &Storage, site: &str, records: &[DomainRecord]) -> Result<(), KvError> {
    let json = serde_json::to_string(records)
        .map_err(|e| KvError::Io(std::io::Error::other(e.to_string())))?;
    storage.meta_set(site, META_KEY, &json)
}

impl DomainIndex {
    pub fn new(base_domain: &str, public_ips: Vec<IpAddr>, resolver: Box<dyn Resolve>) -> Self {
        DomainIndex {
            owners: Mutex::new(HashMap::new()),
            routes: RwLock::new(Routes::default()),
            resolver,
            base_domain: base_domain.to_owned(),
            public_ips,
        }
    }

    fn owners(&self) -> MutexGuard<'_, HashMap<String, String>> {
        self.owners.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Build the indexes from every site that already has a database
    /// (`getIndex` + `rebuildActive`, done once at startup). Sites without
    /// `data/db.sqlite` are skipped so no database is created as a side effect.
    pub fn load(&self, storage: &Storage, sites_dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(sites_dir) else {
            return; // no sites dir yet
        };
        let mut sites: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        sites.sort();
        for site in sites {
            match storage.meta_get_if_exists(&site, META_KEY) {
                Ok(Some(raw)) => {
                    let records = parse_records(&site, &raw);
                    let mut owners = self.owners();
                    for r in &records {
                        owners.insert(r.domain.clone(), site.clone());
                    }
                    drop(owners);
                    self.refresh_routes(&site, &records);
                }
                Ok(None) => {}
                Err(e) => eprintln!("[domains] {site}: reading custom domains: {e}"),
            }
        }
    }

    /// Re-derive the routing view of one site from its records.
    fn refresh_routes(&self, site: &str, records: &[DomainRecord]) {
        let mut routes = self.routes.write().unwrap_or_else(|e| e.into_inner());
        routes.active.retain(|_, s| s != site);
        routes.primary.remove(site);
        for r in records.iter().filter(|r| r.status == DomainStatus::Active) {
            routes.active.insert(r.domain.clone(), site.to_owned());
            if r.primary {
                routes.primary.insert(site.to_owned(), r.domain.clone());
            }
        }
    }

    /// `siteForDomain`: the site served at `hostname` (lowercase, no port, no
    /// trailing dot) via an ACTIVE custom domain.
    pub fn site_for_domain(&self, hostname: &str) -> Option<String> {
        let routes = self.routes.read().unwrap_or_else(|e| e.into_inner());
        routes.active.get(hostname).cloned()
    }

    /// `primaryDomain`: the site's active primary domain, its canonical host.
    pub fn primary_domain(&self, site: &str) -> Option<String> {
        let routes = self.routes.read().unwrap_or_else(|e| e.into_inner());
        routes.primary.get(site).cloned()
    }

    /// `listDomains`.
    pub fn list(&self, storage: &Storage, site: &str) -> Result<Vec<DomainRecord>, KvError> {
        read_records(storage, site)
    }

    /// `addDomain`: attach as pending. Primary when `primary` is true, or by
    /// default when the site has no primary yet; re-adding an attached domain
    /// keeps its record and only applies `primary`.
    pub fn add(
        &self,
        storage: &Storage,
        site: &str,
        domain: &str,
        primary: Option<bool>,
    ) -> Result<DomainRecord, DomainError> {
        let mut owners = self.owners();
        if owners.get(domain).is_some_and(|o| o != site) {
            return Err(DomainError::Api(
                StatusCode::CONFLICT,
                format!("{domain} is already attached to another site"),
            ));
        }
        let mut records = read_records(storage, site)?;
        let idx = match records.iter().position(|r| r.domain == domain) {
            Some(i) => i,
            None => {
                records.push(DomainRecord {
                    domain: domain.to_owned(),
                    status: DomainStatus::Pending,
                    primary: false,
                    added_at: kv::now_ms(),
                    verified_at: None,
                    last_check: None,
                });
                records.len() - 1
            }
        };
        let make_primary = primary.unwrap_or_else(|| !records.iter().any(|r| r.primary));
        if make_primary {
            for (i, r) in records.iter_mut().enumerate() {
                r.primary = i == idx;
            }
        } else if primary == Some(false) {
            records[idx].primary = false;
        }
        write_records(storage, site, &records)?;
        owners.insert(domain.to_owned(), site.to_owned());
        self.refresh_routes(site, &records);
        Ok(records[idx].clone())
    }

    /// `removeDomain`: false if the site didn't have it.
    pub fn remove(&self, storage: &Storage, site: &str, domain: &str) -> Result<bool, KvError> {
        let mut owners = self.owners();
        let records = read_records(storage, site)?;
        let next: Vec<DomainRecord> = records
            .iter()
            .filter(|r| r.domain != domain)
            .cloned()
            .collect();
        if next.len() == records.len() {
            return Ok(false);
        }
        write_records(storage, site, &next)?;
        owners.remove(domain);
        self.refresh_routes(site, &next);
        Ok(true)
    }

    /// `setPrimary`: make `domain` the primary, or clear it with `None`.
    pub fn set_primary(
        &self,
        storage: &Storage,
        site: &str,
        domain: Option<&str>,
    ) -> Result<Vec<DomainRecord>, DomainError> {
        let _owners = self.owners();
        let mut records = read_records(storage, site)?;
        if let Some(d) = domain
            && !records.iter().any(|r| r.domain == d)
        {
            return Err(not_attached(d));
        }
        for r in &mut records {
            r.primary = Some(r.domain.as_str()) == domain;
        }
        write_records(storage, site, &records)?;
        self.refresh_routes(site, &records);
        Ok(records)
    }

    /// `forgetSite`: a deleted site's domains stop routing and passing the TLS
    /// gate (its meta table goes with its directory).
    pub fn forget_site(&self, site: &str) {
        self.owners().retain(|_, s| s != site);
        self.refresh_routes(site, &[]);
    }

    /// `serverIps`: `SINGLEPAGE_PUBLIC_IPS`, else what `BASE_DOMAIN` resolves to.
    async fn server_ips(&self) -> DnsResult {
        if !self.public_ips.is_empty() {
            return Ok(self.public_ips.clone());
        }
        self.resolver.lookup(&self.base_domain).await
    }

    /// At least one address, and every address one of ours (a stray record
    /// would let ACME validate against another machine). Addresses compare
    /// as parsed IPs (IPv4-mapped IPv6 as IPv4); they are reported in their
    /// canonical text form.
    pub async fn check(&self, domain: &str) -> CheckResult {
        let base = &self.base_domain;
        let text = |ips: &[IpAddr]| ips.iter().map(IpAddr::to_string).collect::<Vec<_>>();
        let fail = |ips: &[IpAddr], expected: &[IpAddr], error: String| CheckResult {
            ok: false,
            ips: text(ips),
            expected: text(expected),
            error: Some(error),
        };
        let canonical = |ips: Vec<IpAddr>| -> Vec<IpAddr> {
            ips.into_iter().map(|ip| ip.to_canonical()).collect()
        };
        let expected = match self.server_ips().await {
            Ok(e) => canonical(e),
            Err(e) => return fail(&[], &[], format!("can't resolve {base}: {e}")),
        };
        if expected.is_empty() {
            return fail(
                &[],
                &expected,
                format!(
                    "can't determine this server's IPs ({base} has no A/AAAA records; set SINGLEPAGE_PUBLIC_IPS)"
                ),
            );
        }
        let ips = match self.resolver.lookup(domain).await {
            Ok(ips) => canonical(ips),
            Err(e) => return fail(&[], &expected, format!("DNS lookup failed: {e}")),
        };
        if ips.is_empty() {
            return fail(&ips, &expected, "no A/AAAA records yet".into());
        }
        let stray = text(&ips.iter().copied().filter(|ip| !expected.contains(ip)).collect::<Vec<_>>());
        if !stray.is_empty() {
            let error = format!("points at {}, not this server", stray.join(", "));
            return fail(&ips, &expected, error);
        }
        CheckResult {
            ok: true,
            ips: text(&ips),
            expected: text(&expected),
            error: None,
        }
    }

    /// The write half of `verifyDomain`: record `check` on the (re-read)
    /// record, activating a pending one on success. Never demotes.
    fn record_check(
        &self,
        storage: &Storage,
        site: &str,
        domain: &str,
        check: &CheckResult,
    ) -> Result<DomainRecord, DomainError> {
        let _owners = self.owners();
        let mut records = match read_records(storage, site) {
            Ok(r) => r,
            // The site was deleted while DNS was being checked.
            Err(KvError::NoSite) => return Err(not_attached(domain)),
            Err(e) => return Err(e.into()),
        };
        let Some(idx) = records.iter().position(|r| r.domain == domain) else {
            return Err(not_attached(domain));
        };
        let now = kv::now_ms();
        let r = &mut records[idx];
        r.last_check = Some(LastCheck {
            at: now,
            ips: check.ips.clone(),
            error: check.error.clone(),
        });
        if check.ok && r.status != DomainStatus::Active {
            r.status = DomainStatus::Active;
            r.verified_at = Some(now);
        }
        write_records(storage, site, &records)?;
        self.refresh_routes(site, &records);
        Ok(records[idx].clone())
    }

    /// Snapshot of (domain, owning site) for the sweep.
    fn attached(&self) -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = self
            .owners()
            .iter()
            .map(|(d, s)| (d.clone(), s.clone()))
            .collect();
        v.sort();
        v
    }
}

/// Run a storage-touching domain operation on the blocking pool.
async fn blocking<T: Send + 'static>(
    state: &AppState,
    f: impl FnOnce(&DomainIndex, &Storage) -> Result<T, DomainError> + Send + 'static,
) -> Result<T, DomainError> {
    let st = state.clone();
    match tokio::task::spawn_blocking(move || f(st.domains(), st.storage())).await {
        Ok(r) => r,
        Err(e) => Err(DomainError::Storage(KvError::Io(std::io::Error::other(e)))),
    }
}

/// `verifyDomain`: re-check DNS and persist the outcome.
pub async fn verify_domain(
    state: &AppState,
    site: &str,
    domain: &str,
) -> Result<(DomainRecord, CheckResult), DomainError> {
    let check = state.domains().check(domain).await;
    let (s, d, c) = (site.to_owned(), domain.to_owned(), check.clone());
    let record = blocking(state, move |idx, storage| {
        idx.record_check(storage, &s, &d, &c)
    })
    .await?;
    Ok((record, check))
}

/// `addDomain` on the blocking pool.
pub async fn add_domain(
    state: &AppState,
    site: &str,
    domain: &str,
    primary: Option<bool>,
) -> Result<DomainRecord, DomainError> {
    let (s, d) = (site.to_owned(), domain.to_owned());
    blocking(state, move |idx, storage| idx.add(storage, &s, &d, primary)).await
}

pub async fn list_domains(state: &AppState, site: &str) -> Result<Vec<DomainRecord>, DomainError> {
    let s = site.to_owned();
    blocking(state, move |idx, storage| Ok(idx.list(storage, &s)?)).await
}

pub async fn remove_domain(
    state: &AppState,
    site: &str,
    domain: &str,
) -> Result<bool, DomainError> {
    let (s, d) = (site.to_owned(), domain.to_owned());
    blocking(state, move |idx, storage| Ok(idx.remove(storage, &s, &d)?)).await
}

pub async fn set_primary(
    state: &AppState,
    site: &str,
    domain: Option<String>,
) -> Result<Vec<DomainRecord>, DomainError> {
    let s = site.to_owned();
    blocking(state, move |idx, storage| {
        idx.set_primary(storage, &s, domain.as_deref())
    })
    .await
}

/// `sweepPending`: re-check every pending domain once, one at a time.
pub async fn sweep_pending(state: &AppState) {
    for (domain, site) in state.domains().attached() {
        let (s, d) = (site.clone(), domain.clone());
        let pending = blocking(state, move |idx, storage| {
            Ok(idx
                .list(storage, &s)
                .unwrap_or_default()
                .iter()
                .any(|r| r.domain == d && r.status == DomainStatus::Pending))
        })
        .await
        .unwrap_or(false);
        if !pending {
            continue;
        }
        match verify_domain(state, &site, &domain).await {
            Ok((r, _)) if r.status == DomainStatus::Active => {
                println!("[domains] {domain} -> {site} is now active");
            }
            Ok(_) => {}
            Err(e) => eprintln!("[domains] checking {domain}: {e}"),
        }
    }
}

/// `startDomainSweep`: re-check pending domains every
/// [`crate::Config::domain_sweep`] (first run one interval after start). Runs
/// until the returned task is aborted.
pub fn start_sweep(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let every = state.config().domain_sweep;
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            sweep_pending(&state).await;
        }
    })
}

/// The resolver the server uses: real DNS behind the optional test map.
pub fn default_resolver(test_dns: &HashMap<String, Vec<IpAddr>>) -> Box<dyn Resolve> {
    if test_dns.is_empty() {
        Box::new(HickoryResolver::default())
    } else {
        eprintln!(
            "WARNING: SINGLEPAGE_UNSAFE_TEST_DNS is set; custom-domain DNS checks use a static map"
        );
        Box::new(StaticDns {
            map: test_dns.clone(),
            inner: HickoryResolver::default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::NoEvents;
    use std::sync::Arc;

    #[test]
    fn normalisation() {
        let n = |s: &str| normalize_domain(s, "localhost");
        assert_eq!(n("  SHOP.Example.COM. "), Ok("shop.example.com".into()));
        assert_eq!(n("a-b.c-d.io"), Ok("a-b.c-d.io".into()));
        assert_eq!(
            n("xn--bcher-kva.example"),
            Ok("xn--bcher-kva.example".into())
        );
        for (input, err) in [
            ("", "a 'domain' is required"),
            ("   ", "a 'domain' is required"),
            (".", "a 'domain' is required"),
            (
                "https://shop.example.com",
                "give a bare hostname (no scheme, port, or path)",
            ),
            (
                "shop.example.com:8080",
                "give a bare hostname (no scheme, port, or path)",
            ),
            (
                "a\u{a0}b.com",
                "give a bare hostname (no scheme, port, or path)",
            ),
            ("a#b.com", "give a bare hostname (no scheme, port, or path)"),
            ("1.2.3.4", "IP addresses can't be custom domains"),
            ("255.255.255.255", "IP addresses can't be custom domains"),
            ("01.2.3.4", "\"01.2.3.4\" is not a valid hostname"),
            ("256.1.1.1", "\"256.1.1.1\" is not a valid hostname"),
            ("com", "\"com\" is not a valid hostname"),
            ("localhost", "\"localhost\" is not a valid hostname"),
            ("a..b.com", "\"a..b.com\" is not a valid hostname"),
            (
                "-a.example.com",
                "\"-a.example.com\" is not a valid hostname",
            ),
            (
                "a-.example.com",
                "\"a-.example.com\" is not a valid hostname",
            ),
            (
                "under_score.example.com",
                "\"under_score.example.com\" is not a valid hostname",
            ),
            (
                "shop.example.123",
                "\"shop.example.123\" is not a valid hostname",
            ),
            (
                "bücher.example",
                "\"bücher.example\" is not a valid hostname",
            ),
            (
                "shop.localhost",
                "localhost and its subdomains are managed by single-page itself",
            ),
            ("12", "\"12\" is not a valid hostname"),
        ] {
            assert_eq!(n(input), Err(err.to_owned()), "{input:?}");
        }
        assert_eq!(
            n(&format!("{}.example.com", "a".repeat(63))).map(|_| ()),
            Ok(())
        );
        assert!(n(&format!("{}.example.com", "a".repeat(64))).is_err());
        assert_eq!(
            n(&format!("{}com", "a.".repeat(127))),
            Err("domain is too long".into())
        );
        // With a real base domain, .localhost is refused on its own rule.
        let e = |s: &str| normalize_domain(s, "Example.com");
        assert_eq!(
            e("shop.example.com"),
            Err("example.com and its subdomains are managed by single-page itself".into())
        );
        assert_eq!(
            e("example.com"),
            Err("example.com and its subdomains are managed by single-page itself".into())
        );
        assert_eq!(e("notexample.com"), Ok("notexample.com".into()));
        assert_eq!(
            e("shop.localhost"),
            Err("localhost names can't be custom domains".into())
        );
    }

    // `JSON.stringify(records)` as the Bun server stores it (a pending record
    // with a failed check and an active primary), byte for byte.
    const BUN_RECORDS: &str = r#"[{"domain":"a.example.invalid","status":"pending","primary":false,"addedAt":1764000000000,"verifiedAt":null,"lastCheck":{"at":1764000000123,"ips":[],"error":"no A/AAAA records yet"}},{"domain":"shop.example.com","status":"active","primary":true,"addedAt":1764000000001,"verifiedAt":1764000000500,"lastCheck":{"at":1764000000500,"ips":["203.0.113.10"],"error":null}},{"domain":"new.example.com","status":"pending","primary":false,"addedAt":1764000000002,"verifiedAt":null,"lastCheck":null}]"#;

    #[test]
    fn bun_records_round_trip() {
        let records = parse_records("s", BUN_RECORDS);
        assert_eq!(records.len(), 3);
        assert_eq!(records[1].status, DomainStatus::Active);
        assert_eq!(serde_json::to_string(&records).expect("json"), BUN_RECORDS);
        assert!(parse_records("s", "").is_empty());
        assert!(parse_records("s", "{}").is_empty());
        assert!(parse_records("s", "nope").is_empty());
        // A record of the wrong shape is skipped, the rest kept.
        let mixed = r#"[{"domain":"x"},{"domain":"y.example","status":"active","primary":false,"addedAt":1,"verifiedAt":2,"lastCheck":null}]"#;
        assert_eq!(parse_records("s", mixed).len(), 1);
    }

    struct Fixed(HashMap<String, DnsResult>);
    impl Resolve for Fixed {
        fn lookup<'a>(&'a self, hostname: &'a str) -> DnsFuture<'a> {
            let r = self.0.get(hostname).cloned().unwrap_or(Ok(vec![]));
            Box::pin(async move { r })
        }
    }

    fn fixed(entries: &[(&str, DnsResult)]) -> Box<dyn Resolve> {
        Box::new(Fixed(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        ))
    }

    fn ok(ips: &[&str]) -> DnsResult {
        Ok(ips.iter().map(|s| s.parse().expect("ip")).collect())
    }

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| s.parse().expect("ip")).collect()
    }

    #[tokio::test]
    async fn dns_checks() {
        let ours = vec!["203.0.113.10".to_owned(), "2001:db8::1".to_owned()];
        let idx = DomainIndex::new(
            "example.net",
            ips(&["203.0.113.10", "2001:DB8:0::1"]),
            fixed(&[
                ("good.example", ok(&["203.0.113.10", "2001:db8::1"])),
                ("mapped.example", ok(&["::ffff:203.0.113.10"])),
                (
                    "half.example",
                    ok(&["203.0.113.10", "198.51.100.1", "2001:db8::2"]),
                ),
                ("broken.example", Err("SERVFAIL".into())),
            ]),
        );
        let c = idx.check("good.example").await;
        assert_eq!(
            c,
            CheckResult {
                ok: true,
                ips: ours.clone(),
                expected: ours.clone(),
                error: None
            }
        );
        // An IPv4-mapped answer is the IPv4 address.
        let c = idx.check("mapped.example").await;
        assert!(c.ok);
        assert_eq!(c.ips, ["203.0.113.10"]);
        let c = idx.check("half.example").await;
        assert_eq!(
            c.error.as_deref(),
            Some("points at 198.51.100.1, 2001:db8::2, not this server")
        );
        assert!(!c.ok);
        assert_eq!(c.ips.len(), 3);
        let c = idx.check("none.example").await;
        assert_eq!(c.error.as_deref(), Some("no A/AAAA records yet"));
        let c = idx.check("broken.example").await;
        assert_eq!(
            c,
            CheckResult {
                ok: false,
                ips: vec![],
                expected: ours,
                error: Some("DNS lookup failed: SERVFAIL".into())
            }
        );

        // Without SINGLEPAGE_PUBLIC_IPS the base domain's addresses are ours.
        let idx = DomainIndex::new(
            "example.net",
            vec![],
            fixed(&[
                ("example.net", ok(&["192.0.2.1"])),
                ("d.example", ok(&["192.0.2.1"])),
            ]),
        );
        assert!(idx.check("d.example").await.ok);
        let idx = DomainIndex::new("example.net", vec![], fixed(&[]));
        assert_eq!(
            idx.check("d.example").await.error.as_deref(),
            Some(
                "can't determine this server's IPs (example.net has no A/AAAA records; set SINGLEPAGE_PUBLIC_IPS)"
            )
        );
        let idx = DomainIndex::new(
            "example.net",
            vec![],
            fixed(&[("example.net", Err("timeout".into()))]),
        );
        let c = idx.check("d.example").await;
        assert_eq!(
            (c.error.as_deref(), c.expected.len()),
            (Some("can't resolve example.net: timeout"), 0)
        );
    }

    #[tokio::test]
    async fn static_map_wins() {
        let map = HashMap::from([
            ("a.example".to_owned(), ips(&["192.0.2.7"])),
            ("e.example".to_owned(), vec![]),
        ]);
        let dns = StaticDns {
            map,
            inner: Fixed(HashMap::from([(
                "b.example".to_owned(),
                ok(&["192.0.2.8"]),
            )])),
        };
        assert_eq!(dns.lookup("A.Example.").await, ok(&["192.0.2.7"]));
        assert_eq!(dns.lookup("e.example").await, ok(&[]));
        assert_eq!(dns.lookup("b.example").await, ok(&["192.0.2.8"]));
    }

    fn storage_with_site(dir: &std::path::Path, site: &str) -> Storage {
        std::fs::create_dir_all(dir.join(site)).expect("mkdir");
        let quota = crate::config::KvQuota {
            bytes: 1_000_000_000,
            rows: 1_000_000_000,
            user_keys: 1_000_000_000,
        };
        Storage::new(dir.to_path_buf(), quota, Arc::new(NoEvents))
    }

    #[test]
    fn index_and_primary_rules() {
        let dir = tempfile::tempdir().expect("tempdir");
        let st = storage_with_site(dir.path(), "s");
        std::fs::create_dir_all(dir.path().join("t")).expect("mkdir");
        let idx = DomainIndex::new("localhost", ips(&["192.0.2.1"]), fixed(&[]));

        let a = idx.add(&st, "s", "a.example", None).expect("add");
        assert!(a.primary && a.status == DomainStatus::Pending && a.last_check.is_none());
        let b = idx.add(&st, "s", "b.example", None).expect("add");
        assert!(!b.primary);
        let c = idx.add(&st, "s", "c.example", Some(true)).expect("add");
        assert!(c.primary);
        let flags = |idx: &DomainIndex| {
            idx.list(&st, "s")
                .expect("list")
                .iter()
                .map(|r| r.primary)
                .collect::<Vec<_>>()
        };
        assert_eq!(flags(&idx), [false, false, true]);
        // Re-add keeps the record, applies primary.
        let again = idx.add(&st, "s", "a.example", Some(true)).expect("add");
        assert_eq!(again.added_at, a.added_at);
        assert_eq!(flags(&idx), [true, false, false]);
        idx.add(&st, "s", "a.example", Some(false)).expect("add");
        assert_eq!(flags(&idx), [false, false, false]);
        // Owned elsewhere: 409.
        assert!(matches!(
            idx.add(&st, "t", "b.example", None),
            Err(DomainError::Api(StatusCode::CONFLICT, _))
        ));

        // Pending domains don't route; activation does, and primary follows.
        assert_eq!(idx.site_for_domain("a.example"), None);
        let pass = CheckResult {
            ok: true,
            ips: vec!["192.0.2.1".into()],
            expected: vec!["192.0.2.1".into()],
            error: None,
        };
        let r = idx
            .record_check(&st, "s", "a.example", &pass)
            .expect("check");
        assert_eq!(r.status, DomainStatus::Active);
        assert!(r.verified_at.is_some());
        assert_eq!(idx.site_for_domain("a.example").as_deref(), Some("s"));
        assert_eq!(idx.primary_domain("s"), None); // not primary
        idx.set_primary(&st, "s", Some("a.example"))
            .expect("primary");
        assert_eq!(idx.primary_domain("s").as_deref(), Some("a.example"));
        // A pending primary doesn't count.
        idx.set_primary(&st, "s", Some("b.example"))
            .expect("primary");
        assert_eq!(idx.primary_domain("s"), None);
        assert!(matches!(
            idx.set_primary(&st, "s", Some("zz.example")),
            Err(DomainError::Api(StatusCode::NOT_FOUND, _))
        ));
        idx.set_primary(&st, "s", Some("a.example"))
            .expect("primary");

        // A failing check is recorded but never demotes.
        let fail = CheckResult {
            ok: false,
            ips: vec![],
            expected: vec![],
            error: Some("DNS lookup failed: x".into()),
        };
        let verified = r.verified_at;
        let r = idx
            .record_check(&st, "s", "a.example", &fail)
            .expect("check");
        assert_eq!(r.status, DomainStatus::Active);
        assert_eq!(r.verified_at, verified);
        assert_eq!(
            r.last_check.as_ref().and_then(|c| c.error.as_deref()),
            Some("DNS lookup failed: x")
        );
        assert_eq!(idx.site_for_domain("a.example").as_deref(), Some("s"));

        // A fresh index loaded from disk sees the same state.
        let fresh = DomainIndex::new("localhost", vec![], fixed(&[]));
        fresh.load(&st, dir.path());
        assert_eq!(fresh.site_for_domain("a.example").as_deref(), Some("s"));
        assert_eq!(fresh.primary_domain("s").as_deref(), Some("a.example"));
        assert!(matches!(
            fresh.add(&st, "t", "c.example", None),
            Err(DomainError::Api(StatusCode::CONFLICT, _))
        ));
        // load() didn't create a database for the site without one.
        assert!(!dir.path().join("t/data").exists());

        // Removal and forgetting.
        assert!(idx.remove(&st, "s", "a.example").expect("rm"));
        assert!(!idx.remove(&st, "s", "a.example").expect("rm"));
        assert_eq!(idx.site_for_domain("a.example"), None);
        assert_eq!(idx.primary_domain("s"), None);
        idx.add(&st, "t", "a.example", None).expect("now free");
        idx.forget_site("s");
        assert!(idx.attached().iter().all(|(_, s)| s != "s"));
        assert_eq!(
            idx.record_check(&st, "s", "nope.example", &pass)
                .err()
                .map(|e| e.to_string()),
            Some("nope.example is not attached to this site".into())
        );
    }
}
