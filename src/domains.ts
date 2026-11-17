import { join } from "node:path";
import { existsSync, readdirSync } from "node:fs";
import { resolve4, resolve6 } from "node:dns/promises";
import { isIP } from "node:net";
import { SITES_DIR, BASE_DOMAIN } from "./config.ts";
import { metaGet, metaSet } from "./kv.ts";

/**
 * Custom domains: map a real hostname (shop.example.com) onto a site, alongside
 * its <site>.<BASE_DOMAIN> subdomain.
 *
 * Lifecycle: an admin attaches a domain (`pending`); the server resolves it and
 * flips it to `active` once every A/AAAA answer is one of this server's public
 * IPs ("DNS-only activation"). Only active domains route or pass the on-demand
 * TLS `ask` gate (isKnownHost), so Caddy never attempts ACME for a domain that
 * doesn't point here yet. Pending domains are re-checked by a background sweep.
 *
 * Storage: each site's list lives in its backend-only meta table (never in the
 * synced singlepage.json — a deploy-key holder must not be able to claim
 * domains). An in-memory hostname index, built lazily from disk, keeps request
 * routing a Map lookup.
 */

export type DomainStatus = "pending" | "active";

export type DomainRecord = {
  domain: string;
  status: DomainStatus;
  /** Canonical host: once active, other hosts for the site 301 here (page loads only). */
  primary: boolean;
  addedAt: number;
  verifiedAt: number | null;
  /** Result of the most recent DNS check, for `domain list` / troubleshooting. */
  lastCheck: { at: number; ips: string[]; error: string | null } | null;
};

const META_KEY = "custom_domains";

// hostname -> owning site, for every attached domain (pending or active).
let index: Map<string, string> | null = null;

function readRecords(site: string): DomainRecord[] {
  const raw = metaGet(site, META_KEY);
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as DomainRecord[]) : [];
  } catch {
    return [];
  }
}

function writeRecords(site: string, records: DomainRecord[]): void {
  metaSet(site, META_KEY, JSON.stringify(records));
}

/** The hostname index, built on first use from every site's meta table. */
function getIndex(): Map<string, string> {
  if (index) return index;
  index = new Map();
  let sites: string[] = [];
  try {
    sites = readdirSync(SITES_DIR, { withFileTypes: true })
      .filter((d) => d.isDirectory())
      .map((d) => d.name);
  } catch {
    // no sites dir yet
  }
  for (const site of sites) {
    // Only sites that already have a database: opening one via metaGet would
    // otherwise create data/ as a side effect for stray directories.
    if (!existsSync(join(SITES_DIR, site, "data", "db.sqlite"))) continue;
    for (const r of readRecords(site)) index.set(r.domain, site);
  }
  return index;
}

/** Drop the in-memory index (tests; next lookup rebuilds it from disk). */
export function resetDomainIndex(): void {
  index = null;
}

function findRecord(hostname: string): { site: string; record: DomainRecord } | null {
  const site = getIndex().get(hostname);
  if (!site) return null;
  const record = readRecords(site).find((r) => r.domain === hostname);
  return record ? { site, record } : null;
}

// Per-request cache of active hostnames -> site, so routing never touches SQLite.
// Rebuilt whenever records change (add/remove/verify/primary).
let activeCache: Map<string, { site: string; primary: boolean }> | null = null;
let primaryCache: Map<string, string> | null = null;

function rebuildActive(): void {
  activeCache = new Map();
  primaryCache = new Map();
  const sites = new Set(getIndex().values());
  for (const site of sites) {
    if (!existsSync(join(SITES_DIR, site))) continue;
    for (const r of readRecords(site)) {
      if (r.status !== "active") continue;
      activeCache.set(r.domain, { site, primary: r.primary });
      if (r.primary) primaryCache.set(site, r.domain);
    }
  }
}

function changed(): void {
  activeCache = null;
  primaryCache = null;
}

/** Site served at `hostname` via an ACTIVE custom domain, else null. */
export function siteForDomain(hostname: string): string | null {
  if (!activeCache) rebuildActive();
  return activeCache!.get(hostname)?.site ?? null;
}

/** The site's active primary domain (its canonical host), or null. */
export function primaryDomain(site: string): string | null {
  if (!primaryCache) rebuildActive();
  return primaryCache!.get(site) ?? null;
}

// RFC 1123 label: 1–63 chars, alphanumeric + inner hyphens.
const LABEL = /^(?!-)[a-z0-9-]{1,63}(?<!-)$/;

/**
 * Canonicalise a user-supplied domain, or return an error message. Accepts a bare
 * hostname (case/trailing-dot insensitive); rejects schemes, ports, paths, IPs,
 * single-label names, and anything under BASE_DOMAIN or .localhost (those are
 * served as subdomains already, and claiming them would hijack another site).
 */
export function normalizeDomain(input: unknown): { domain: string } | { error: string } {
  const d = String(input ?? "").trim().toLowerCase().replace(/\.$/, "");
  if (!d) return { error: "a 'domain' is required" };
  if (/[/:@?#\s]/.test(d)) return { error: "give a bare hostname (no scheme, port, or path)" };
  if (isIP(d)) return { error: "IP addresses can't be custom domains" };
  if (d.length > 253) return { error: "domain is too long" };
  const labels = d.split(".");
  if (labels.length < 2 || !labels.every((l) => LABEL.test(l))) {
    return { error: `"${d}" is not a valid hostname` };
  }
  if (/^[0-9]+$/.test(labels.at(-1)!)) return { error: `"${d}" is not a valid hostname` };
  const base = BASE_DOMAIN.toLowerCase();
  if (d === base || d.endsWith(`.${base}`)) {
    return { error: `${base} and its subdomains are managed by single-page itself` };
  }
  if (d === "localhost" || d.endsWith(".localhost")) {
    return { error: "localhost names can't be custom domains" };
  }
  return { domain: d };
}

export function listDomains(site: string): DomainRecord[] {
  return readRecords(site);
}

export class DomainError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
    this.name = "DomainError";
  }
}

/**
 * Attach `domain` to `site` as pending. It becomes primary when `primary` is true,
 * or by default when the site has no primary yet. Re-adding a domain the site
 * already has is a no-op (returns the existing record), apart from `primary`.
 */
export function addDomain(site: string, domain: string, primary?: boolean): DomainRecord {
  const owner = getIndex().get(domain);
  if (owner && owner !== site) {
    throw new DomainError(`${domain} is already attached to another site`, 409);
  }
  const records = readRecords(site);
  let record = records.find((r) => r.domain === domain);
  if (!record) {
    record = {
      domain,
      status: "pending",
      primary: false,
      addedAt: Date.now(),
      verifiedAt: null,
      lastCheck: null,
    };
    records.push(record);
  }
  const makePrimary = primary ?? !records.some((r) => r.primary);
  if (makePrimary) for (const r of records) r.primary = r === record;
  else if (primary === false) record.primary = false;
  writeRecords(site, records);
  getIndex().set(domain, site);
  changed();
  return record;
}

/** Detach `domain` from `site`. Returns false if the site didn't have it. */
export function removeDomain(site: string, domain: string): boolean {
  const records = readRecords(site);
  const next = records.filter((r) => r.domain !== domain);
  if (next.length === records.length) return false;
  writeRecords(site, next);
  getIndex().delete(domain);
  changed();
  return true;
}

/** Make `domain` the site's primary (or clear the primary when `domain` is null). */
export function setPrimary(site: string, domain: string | null): DomainRecord[] {
  const records = readRecords(site);
  if (domain !== null && !records.some((r) => r.domain === domain)) {
    throw new DomainError(`${domain} is not attached to this site`, 404);
  }
  for (const r of records) r.primary = r.domain === domain;
  writeRecords(site, records);
  changed();
  return records;
}

/** Forget every domain of a deleted site (its meta table is gone with its dir). */
export function forgetSite(site: string): void {
  const idx = getIndex();
  for (const [domain, owner] of idx) if (owner === site) idx.delete(domain);
  changed();
}

// --- DNS-only activation ------------------------------------------------------

/** Resolves a hostname to its A + AAAA addresses ([] when it has none). */
export type Resolver = (hostname: string) => Promise<string[]>;

const noRecords = (err: unknown): string[] => {
  const code = (err as NodeJS.ErrnoException).code;
  if (code === "ENODATA" || code === "ENOTFOUND") return [];
  throw err;
};

/**
 * Real DNS (resolve4/resolve6 query the configured nameservers directly — no
 * /etc/hosts — and follow CNAME chains to the final addresses).
 */
export const dnsResolver: Resolver = async (hostname) => {
  const [v4, v6] = await Promise.all([
    resolve4(hostname).catch(noRecords),
    resolve6(hostname).catch(noRecords),
  ]);
  return [...v4, ...v6].map((ip) => ip.toLowerCase());
};

// The resolver used when callers don't pass one; swappable so tests (and the
// API handler under test) never hit real DNS.
let defaultResolver: Resolver = dnsResolver;

/** Replace the default resolver (tests). Pass nothing to restore real DNS. */
export function setResolver(resolver: Resolver = dnsResolver): void {
  defaultResolver = resolver;
}

/**
 * This server's public IPs: SINGLEPAGE_PUBLIC_IPS (comma-separated) when set,
 * otherwise whatever BASE_DOMAIN resolves to — the apex has to point here for
 * the host to work at all, so it's a zero-config source of truth.
 */
export async function serverIps(resolver: Resolver = defaultResolver): Promise<string[]> {
  const configured = (process.env.SINGLEPAGE_PUBLIC_IPS ?? "")
    .split(",")
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
  if (configured.length) return configured;
  return resolver(BASE_DOMAIN);
}

export type CheckResult = { ok: boolean; ips: string[]; expected: string[]; error: string | null };

/**
 * Does `domain` point at this server? Requires at least one address and EVERY
 * address to be ours: a stray record (e.g. an old AAAA at a previous host) would
 * let Let's Encrypt validate against the wrong machine and fail issuance.
 */
export async function checkDomain(
  domain: string,
  resolver: Resolver = defaultResolver,
): Promise<CheckResult> {
  let expected: string[];
  try {
    expected = await serverIps(resolver);
  } catch (err) {
    const error = `can't resolve ${BASE_DOMAIN}: ${(err as Error).message}`;
    return { ok: false, ips: [], expected: [], error };
  }
  if (!expected.length) {
    return {
      ok: false,
      ips: [],
      expected,
      error: `can't determine this server's IPs (${BASE_DOMAIN} has no A/AAAA records; set SINGLEPAGE_PUBLIC_IPS)`,
    };
  }
  let ips: string[];
  try {
    ips = await resolver(domain);
  } catch (err) {
    return { ok: false, ips: [], expected, error: `DNS lookup failed: ${(err as Error).message}` };
  }
  if (!ips.length) return { ok: false, ips, expected, error: "no A/AAAA records yet" };
  const stray = ips.filter((ip) => !expected.includes(ip));
  if (stray.length) {
    return { ok: false, ips, expected, error: `points at ${stray.join(", ")}, not this server` };
  }
  return { ok: true, ips, expected, error: null };
}

/**
 * Re-check `domain`'s DNS and persist the outcome: pending -> active on a match.
 * An already-active domain is never demoted here (a transient DNS failure must
 * not take a live site offline); remove it explicitly instead.
 */
export async function verifyDomain(
  site: string,
  domain: string,
  resolver: Resolver = defaultResolver,
): Promise<{ record: DomainRecord; check: CheckResult }> {
  const check = await checkDomain(domain, resolver);
  // Re-read after the await: the domain may have been removed meanwhile.
  const records = readRecords(site);
  const record = records.find((r) => r.domain === domain);
  if (!record) throw new DomainError(`${domain} is not attached to this site`, 404);
  const now = Date.now();
  record.lastCheck = { at: now, ips: check.ips, error: check.error };
  if (check.ok && record.status !== "active") {
    record.status = "active";
    record.verifiedAt = now;
  }
  writeRecords(site, records);
  changed();
  return { record, check };
}

const SWEEP_MS = 10 * 60 * 1000;

/** Re-check every pending domain now (background sweep body; exported for tests). */
export async function sweepPending(resolver: Resolver = defaultResolver): Promise<void> {
  for (const [domain, site] of [...getIndex()]) {
    const found = findRecord(domain);
    if (!found || found.record.status !== "pending") continue;
    try {
      const { record } = await verifyDomain(site, domain, resolver);
      if (record.status === "active") console.log(`[domains] ${domain} -> ${site} is now active`);
    } catch (err) {
      console.error(`[domains] checking ${domain}: ${(err as Error).message}`);
    }
  }
}

/** Start the periodic pending-domain re-check (doesn't keep the process alive). */
export function startDomainSweep(): void {
  const timer = setInterval(() => void sweepPending(), SWEEP_MS);
  timer.unref?.();
}
