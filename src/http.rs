use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use rand::Rng;
use reqwest::Client;
use robotstxt::DefaultMatcher;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use url::{Host, Url};

pub const USER_AGENT: &str = "KrikoMagnet/0.2 (+https://kriko.cc/bot)";
pub const ROBOTS_AGENT: &str = "KrikoMagnet";
pub const ROBOTS_TTL: f64 = 24.0 * 3600.0;
pub const ROBOTS_NEG_TTL: f64 = 300.0;
pub const PAGE_TTL: f64 = 24.0 * 3600.0;
pub const MAX_CACHE_BYTES: usize = 8_000_000;
pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_ROBOTS_BYTES: usize = 512 * 1024;
pub const MAX_REDIRECTS: usize = 10;
pub const MAX_ROBOTS_REDIRECTS: usize = 5;
pub const MAX_ROBOTS_MEM: usize = 2048;
pub const MAX_RATE_LIMITER_HOSTS: usize = 4096;
pub const MAX_RETRIES: usize = 3;
pub const MAX_BACKOFF_S: f64 = 30.0;

pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
            {
                return false;
            }
            // 0.0.0.0/8 ("this host on this network")
            if o[0] == 0 {
                return false;
            }
            // 100.64.0.0/10 (CGNAT)
            if o[0] == 100 && (64..=127).contains(&o[1]) {
                return false;
            }
            // 192.0.0.0/24 (IETF protocol assignments)
            if o[0] == 192 && o[1] == 0 && o[2] == 0 {
                return false;
            }
            // 198.18.0.0/15 (benchmarking)
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return false;
            }
            // 240.0.0.0/4 (reserved / future use)
            if o[0] >= 240 {
                return false;
            }
            true
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return is_public_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
            {
                return false;
            }
            // 2001:db8::/32 (documentation)
            if seg[0] == 0x2001 && seg[1] == 0x0db8 {
                return false;
            }
            // 64:ff9b::/96 (NAT64 well-known prefix)
            if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0; 4] {
                let embedded = std::net::Ipv4Addr::from(((seg[6] as u32) << 16) | (seg[7] as u32));
                return is_public_ip(IpAddr::V4(embedded));
            }
            true
        }
    }
}

pub fn validate_fetch_url(raw: &str) -> Result<Url, String> {
    validate_fetch_url_inner(raw, false)
}

fn validate_fetch_url_inner(raw: &str, allow_loopback: bool) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|e| format!("invalid url: {e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        s => return Err(format!("disallowed scheme: {s}")),
    }
    let Some(host) = url.host() else {
        return Err("missing host".to_string());
    };
    match host {
        Host::Ipv4(v4) => {
            let ip = IpAddr::V4(v4);
            if !is_public_ip(ip) && !(allow_loopback && v4.is_loopback()) {
                return Err("non-public IP address blocked".to_string());
            }
        }
        Host::Ipv6(v6) => {
            let ip = IpAddr::V6(v6);
            if !is_public_ip(ip) && !(allow_loopback && ip.to_canonical().is_loopback()) {
                return Err("non-public IP address blocked".to_string());
            }
        }
        Host::Domain(d) => {
            let norm = d.to_ascii_lowercase();
            let norm = norm.trim_end_matches('.');
            if norm.is_empty() {
                return Err("empty host".to_string());
            }
            if !allow_loopback
                && (norm == "localhost"
                    || norm.ends_with(".localhost")
                    || norm.ends_with(".internal"))
            {
                return Err("internal host blocked".to_string());
            }
            if let Ok(ip) = norm.parse::<IpAddr>()
                && !is_public_ip(ip)
                && !(allow_loopback && ip.to_canonical().is_loopback())
            {
                return Err("non-public IP address blocked".to_string());
            }
        }
    }
    Ok(url)
}

pub fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn host_of(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|h| match u.port() {
                Some(p) => format!("{}:{}", h.to_ascii_lowercase(), p),
                None => h.to_ascii_lowercase(),
            })
        })
        .unwrap_or_default()
}

pub fn origin_of(raw_url: &str) -> String {
    Url::parse(raw_url)
        .ok()
        .map(|u| {
            let host = u.host_str().unwrap_or("").to_ascii_lowercase();
            match u.port() {
                Some(p) => format!("{}://{}:{}", u.scheme(), host, p),
                None => format!("{}://{}", u.scheme(), host),
            }
        })
        .unwrap_or_default()
}

pub fn decode_body(body: &[u8], headers: &HashMap<String, String>) -> String {
    decode_body_capped(body, headers, MAX_BODY_BYTES)
}

fn decode_body_capped(body: &[u8], headers: &HashMap<String, String>, max_bytes: usize) -> String {
    let mut bytes = body;
    let decompressed;
    if body.len() >= 2 && body[0] == 0x1f && body[1] == 0x8b {
        let limit = max_bytes.saturating_add(1) as u64;
        let mut gz = GzDecoder::new(body).take(limit);
        let mut out = Vec::new();
        match gz.read_to_end(&mut out) {
            Ok(_) if out.len() > max_bytes => {
                return String::new();
            }
            Ok(_) if !out.is_empty() => {
                decompressed = out;
                bytes = &decompressed;
            }
            _ => {}
        }
    }
    let _ = headers;
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn retry_after_seconds(value: Option<&str>, now_secs: f64) -> Option<f64> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    if let Ok(secs) = v.parse::<f64>()
        && secs.is_finite()
    {
        return Some(secs.max(0.0));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(v) {
        return Some((dt.timestamp() as f64 - now_secs).max(0.0));
    }
    None
}

#[derive(Clone, Debug)]
pub struct RobotsPolicy {
    pub body: String,
    pub deny_all: bool,
    pub unknown: bool,
    pub crawl_delay_s: Option<f64>,
}

impl RobotsPolicy {
    pub fn parse(body: &str, status: i64) -> Self {
        let deny_all = matches!(status, 401 | 403 | 429) || (500..=599).contains(&status);
        let head: String = body.chars().take(300).collect();
        let is_html = head.to_ascii_lowercase().contains("<html");
        let unknown = body.trim().is_empty() || is_html;
        let crawl_delay_s = if !unknown {
            parse_crawl_delay(body, ROBOTS_AGENT)
        } else {
            None
        };
        Self {
            body: body.to_string(),
            deny_all,
            unknown,
            crawl_delay_s,
        }
    }

    pub fn allowed(&self, url: &str) -> bool {
        if self.deny_all {
            return false;
        }
        if self.unknown {
            return true;
        }
        let mut matcher = DefaultMatcher::default();
        matcher.one_agent_allowed_by_robots(&self.body, ROBOTS_AGENT, url)
    }
}

fn parse_crawl_delay(body: &str, agent: &str) -> Option<f64> {
    let agent_low = agent.to_ascii_lowercase();
    let mut in_group = false;
    let mut specific_match = false;
    let mut seen_rule = false;
    let mut generic_delay: Option<f64> = None;
    let mut specific_delay: Option<f64> = None;

    for raw in body.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            in_group = false;
            specific_match = false;
            seen_rule = false;
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "user-agent" {
            if seen_rule {
                in_group = false;
                specific_match = false;
                seen_rule = false;
            }
            let ua = val.to_ascii_lowercase();
            if ua.is_empty() {
                continue;
            }
            if ua == "*" {
                in_group = true;
            } else if agent_low.contains(&ua) || ua.contains(&agent_low) {
                in_group = true;
                specific_match = true;
            }
        } else {
            seen_rule = true;
            if key == "crawl-delay"
                && in_group
                && let Ok(d) = val.parse::<f64>()
                && d.is_finite()
                && d > 0.0
            {
                let clamped = d.min(MAX_BACKOFF_S);
                if specific_match {
                    specific_delay = Some(clamped);
                } else if generic_delay.is_none() {
                    generic_delay = Some(clamped);
                }
            }
        }
    }
    specific_delay.or(generic_delay)
}

#[derive(Default)]
pub struct FetchStats {
    pub requests: AtomicU64,
    pub cache_hits: AtomicU64,
    pub robots_skips: AtomicU64,
    pub retries: AtomicU64,
    pub bytes: AtomicU64,
}

impl FetchStats {
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "requests": self.requests.load(Ordering::Relaxed),
            "cache_hits": self.cache_hits.load(Ordering::Relaxed),
            "robots_skips": self.robots_skips.load(Ordering::Relaxed),
            "retries": self.retries.load(Ordering::Relaxed),
            "bytes": self.bytes.load(Ordering::Relaxed),
        })
    }
}

#[derive(Debug, serde::Serialize)]
pub struct FetchPruneReport {
    pub expired: usize,
    pub evicted: usize,
    pub robots: usize,
    pub stored_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct FetchResult {
    pub final_url: String,
    pub status: Option<u16>,
    pub status_tag: String,
    pub body: Vec<u8>,
    pub text: String,
    pub headers: HashMap<String, String>,
    pub error: Option<String>,
    pub from_cache: bool,
    pub not_modified: bool,
    pub robots_allowed: Option<bool>,
    pub robots_skipped: bool,
    pub elapsed_ms: f64,
}

impl FetchResult {
    pub fn ok(&self) -> bool {
        self.status == Some(200) && self.error.is_none()
    }
}

pub struct RawResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub headers: HashMap<String, String>,
    pub final_url: String,
}

pub trait Transport: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a str,
        headers: &'a HashMap<String, String>,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>>;

    fn get_capped<'a>(
        &'a self,
        url: &'a str,
        headers: &'a HashMap<String, String>,
        timeout: Duration,
        _max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>> {
        self.get(url, headers, timeout)
    }
}

struct PublicDnsResolver {
    allow_loopback: bool,
}

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let allow_loopback = self.allow_loopback;
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "dns lookup returned no addresses",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            for addr in &addrs {
                let ip = addr.ip();
                let ok = is_public_ip(ip) || (allow_loopback && ip.to_canonical().is_loopback());
                if !ok {
                    return Err(Box::new(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "resolved address is not public",
                    ))
                        as Box<dyn std::error::Error + Send + Sync>);
                }
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub struct ReqwestTransport {
    client: Client,
    allow_loopback: bool,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, String> {
        Self::build(false)
    }

    #[cfg(test)]
    pub(crate) fn new_allowing_loopback() -> Result<Self, String> {
        Self::build(true)
    }

    fn build(allow_loopback: bool) -> Result<Self, String> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(Arc::new(PublicDnsResolver { allow_loopback }))
            .build()
            .map_err(|e| format!("http client: {e}"))?;
        Ok(Self {
            client,
            allow_loopback,
        })
    }
}

impl Transport for ReqwestTransport {
    fn get<'a>(
        &'a self,
        url: &'a str,
        headers: &'a HashMap<String, String>,
        timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>> {
        self.get_capped(url, headers, timeout, MAX_BODY_BYTES)
    }

    fn get_capped<'a>(
        &'a self,
        url: &'a str,
        headers: &'a HashMap<String, String>,
        timeout: Duration,
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>> {
        Box::pin(async move {
            validate_fetch_url_inner(url, self.allow_loopback)?;
            let mut req = self.client.get(url).timeout(timeout);
            for (k, v) in headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let mut resp = req.send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let final_url = resp.url().to_string();
            let mut hdrs = HashMap::new();
            for (k, v) in resp.headers() {
                if let Ok(vs) = v.to_str() {
                    hdrs.insert(k.as_str().to_ascii_lowercase(), vs.to_string());
                }
            }
            if let Some(cl) = resp.content_length()
                && cl > max_bytes as u64
            {
                return Err(format!(
                    "response body exceeds limit ({cl} > {max_bytes} bytes)"
                ));
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
                if bytes.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(format!("response body exceeds limit ({max_bytes} bytes)"));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(RawResponse {
                status,
                body: bytes,
                headers: hdrs,
                final_url,
            })
        })
    }
}

struct RateLimiter {
    min_interval: Duration,
    hosts: Mutex<HashMap<String, Arc<AsyncMutex<Option<Instant>>>>>,
}

impl RateLimiter {
    fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            hosts: Mutex::new(HashMap::new()),
        }
    }

    fn prune_locked(
        map: &mut HashMap<String, Arc<AsyncMutex<Option<Instant>>>>,
        max_idle: Duration,
    ) {
        map.retain(|_, slot| {
            if Arc::strong_count(slot) > 1 {
                return true;
            }
            match slot.try_lock() {
                Ok(guard) => guard.is_some_and(|last| last.elapsed() < max_idle),
                Err(_) => true,
            }
        });
    }

    fn prune(&self) {
        let max_idle = self
            .min_interval
            .max(Duration::from_secs_f64(MAX_BACKOFF_S * 2.0));
        let mut map = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        Self::prune_locked(&mut map, max_idle);
    }

    async fn wait(&self, host: &str, crawl_delay_s: Option<f64>) {
        let interval = crawl_delay_s
            .filter(|d| d.is_finite() && *d >= 0.0)
            .map(|d| {
                self.min_interval
                    .max(Duration::from_secs_f64(d.min(MAX_BACKOFF_S)))
            })
            .unwrap_or(self.min_interval);
        if interval.is_zero() {
            return;
        }
        let max_idle = self
            .min_interval
            .max(Duration::from_secs_f64(MAX_BACKOFF_S * 2.0));
        let slot = {
            let mut map = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            if map.len() >= MAX_RATE_LIMITER_HOSTS && !map.contains_key(host) {
                Self::prune_locked(&mut map, max_idle);
                if map.len() >= MAX_RATE_LIMITER_HOSTS
                    && let Some(evict) = map
                        .iter()
                        .find(|(_, s)| Arc::strong_count(s) == 1)
                        .map(|(k, _)| k.clone())
                {
                    map.remove(&evict);
                }
            }
            map.entry(host.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(None)))
                .clone()
        };
        let mut last = slot.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < interval {
                tokio::time::sleep(interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }
}

#[derive(Clone, Copy)]
pub struct GetOpts {
    pub check_robots: bool,
    pub use_cache: bool,
    pub timeout_s: f64,
    pub conditional: bool,
    /// Retries after the first attempt. A result page needs one retry, not three.
    pub retries: usize,
}

impl Default for GetOpts {
    fn default() -> Self {
        Self {
            check_robots: true,
            use_cache: true,
            timeout_s: 25.0,
            conditional: false,
            retries: MAX_RETRIES,
        }
    }
}

pub struct Fetcher {
    conn: Mutex<Connection>,
    transport: Box<dyn Transport>,
    limiter: RateLimiter,
    sem: Semaphore,
    robots_mem: Mutex<HashMap<String, (f64, RobotsPolicy)>>,
    robots_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    pub cache_ttl: f64,
    pub robots_ttl: f64,
    pub min_interval_s: f64,
    pub stats: FetchStats,
}

impl Fetcher {
    pub fn open(cache_path: &Path) -> Result<Self, String> {
        let transport = ReqwestTransport::new()?;
        Self::with_transport(cache_path, Box::new(transport), 8, 1.0)
    }

    pub fn with_transport(
        cache_path: &Path,
        transport: Box<dyn Transport>,
        concurrency: usize,
        min_interval_s: f64,
    ) -> Result<Self, String> {
        if let Some(parent) = cache_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let conn = Connection::open(cache_path).map_err(|e| format!("open fetch cache: {e}"))?;
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=30000;
             CREATE TABLE IF NOT EXISTS http_cache(
                 url TEXT PRIMARY KEY, status INTEGER, headers TEXT, body BLOB, fetched_at REAL);
             CREATE TABLE IF NOT EXISTS robots(
                 origin TEXT PRIMARY KEY, status INTEGER, body TEXT, fetched_at REAL);",
        )
        .map_err(|e| format!("init fetch cache: {e}"))?;
        let min_interval_s = if min_interval_s.is_finite() {
            min_interval_s.max(0.0)
        } else {
            1.0
        };
        Ok(Self {
            conn: Mutex::new(conn),
            transport,
            limiter: RateLimiter::new(Duration::from_secs_f64(min_interval_s)),
            sem: Semaphore::new(concurrency.max(1)),
            robots_mem: Mutex::new(HashMap::new()),
            robots_locks: Mutex::new(HashMap::new()),
            cache_ttl: PAGE_TTL,
            robots_ttl: ROBOTS_TTL,
            min_interval_s,
            stats: FetchStats::default(),
        })
    }

    pub fn default_cache_path() -> PathBuf {
        PathBuf::from("data").join("fetch_cache.sqlite")
    }

    fn robots_ttl_for_status(&self, status: i64) -> f64 {
        if status == 0 || (500..=599).contains(&status) {
            self.robots_ttl.min(ROBOTS_NEG_TTL)
        } else {
            self.robots_ttl
        }
    }

    fn robots_mem_insert(&self, origin: String, expires_at: f64, policy: RobotsPolicy) {
        let mut mem = self
            .robots_mem
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if mem.len() >= MAX_ROBOTS_MEM && !mem.contains_key(&origin) {
            let now = now_epoch();
            mem.retain(|_, (exp, _)| *exp > now);
            if mem.len() >= MAX_ROBOTS_MEM
                && let Some(oldest) = mem
                    .iter()
                    .min_by(|a, b| a.1.0.total_cmp(&b.1.0))
                    .map(|(k, _)| k.clone())
            {
                mem.remove(&oldest);
            }
        }
        mem.insert(origin, (expires_at, policy));
    }

    pub fn prune(&self, max_age_s: f64, max_bytes: u64, vacuum: bool) -> FetchPruneReport {
        let now = now_epoch();
        let report = {
            let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
            let expired = conn
                .execute(
                    "DELETE FROM http_cache WHERE fetched_at < ?1",
                    params![now - max_age_s],
                )
                .unwrap_or(0);
            let neg_ttl = self.robots_ttl.min(ROBOTS_NEG_TTL);
            let robots = conn
                .execute(
                    "DELETE FROM robots
                     WHERE fetched_at < ?1
                        OR ((status = 0 OR (status >= 500 AND status <= 599)) AND fetched_at < ?2)",
                    params![now - self.robots_ttl, now - neg_ttl],
                )
                .unwrap_or(0);
            let evicted = if max_bytes > 0 {
                conn.execute(
                    "DELETE FROM http_cache WHERE url IN (
                         SELECT url FROM (
                             SELECT url, SUM(length(body) + length(headers))
                                 OVER (ORDER BY fetched_at DESC, url) AS running
                             FROM http_cache)
                         WHERE running > ?1)",
                    params![max_bytes as i64],
                )
                .unwrap_or(0)
            } else {
                0
            };
            let stored_bytes: i64 = conn
                .query_row(
                    "SELECT COALESCE(SUM(length(body) + length(headers)), 0) FROM http_cache",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let compact = if vacuum {
                "VACUUM; PRAGMA wal_checkpoint(TRUNCATE);"
            } else {
                "PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);"
            };
            let _ = conn.execute_batch(compact);
            FetchPruneReport {
                expired,
                evicted,
                robots,
                stored_bytes: stored_bytes.max(0) as u64,
            }
        };
        {
            let mut mem = self
                .robots_mem
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            mem.retain(|_, (exp, _)| *exp > now);
        }
        {
            let mut locks = self
                .robots_locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        self.limiter.prune();
        report
    }

    fn cache_get(
        &self,
        url: &str,
        ttl: Option<f64>,
    ) -> Option<(i64, HashMap<String, String>, Vec<u8>)> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let row: Option<(i64, String, Vec<u8>, f64)> = conn
            .query_row(
                "SELECT status, headers, body, fetched_at FROM http_cache WHERE url=?1",
                params![url],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (status, hdrs_raw, body, fetched_at) = row?;
        if let Some(max_age) = ttl
            && (max_age <= 0.0 || now_epoch() - fetched_at > max_age)
        {
            return None;
        }
        let hdrs: HashMap<String, String> = serde_json::from_str(&hdrs_raw).unwrap_or_default();
        Some((status, hdrs, body))
    }

    fn cache_set(&self, url: &str, status: i64, headers: &HashMap<String, String>, body: &[u8]) {
        if body.len() > MAX_CACHE_BYTES {
            return;
        }
        let hdrs = serde_json::to_string(headers).unwrap_or_else(|_| "{}".to_string());
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO http_cache(url,status,headers,body,fetched_at) VALUES (?1,?2,?3,?4,?5)",
            params![url, status, hdrs, body, now_epoch()],
        );
    }

    fn cache_touch(&self, url: &str) {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute(
            "UPDATE http_cache SET fetched_at=?1 WHERE url=?2",
            params![now_epoch(), url],
        );
    }

    fn robots_db_get(&self, origin: &str) -> Option<(i64, String, f64)> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let row: Option<(i64, String, f64)> = conn
            .query_row(
                "SELECT status, body, fetched_at FROM robots WHERE origin=?1",
                params![origin],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (status, body, fetched_at) = row?;
        let ttl = self.robots_ttl_for_status(status);
        if now_epoch() - fetched_at > ttl {
            return None;
        }
        Some((status, body, fetched_at))
    }

    fn robots_db_set(&self, origin: &str, status: i64, body: &str, fetched_at: f64) {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO robots(origin,status,body,fetched_at) VALUES (?1,?2,?3,?4)",
            params![origin, status, body, fetched_at],
        );
    }

    pub async fn robots_policy(&self, url: &str) -> RobotsPolicy {
        if validate_fetch_url(url).is_err() {
            return RobotsPolicy::parse("", 403);
        }
        let origin = origin_of(url);
        let now = now_epoch();
        if let Some((exp, p)) = self
            .robots_mem
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&origin)
            .cloned()
            && now < exp
        {
            return p;
        }
        let lock = {
            let mut map = self
                .robots_locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.entry(origin.clone())
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        let _guard = lock.lock().await;
        let now = now_epoch();
        if let Some((exp, p)) = self
            .robots_mem
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&origin)
            .cloned()
            && now < exp
        {
            return p;
        }
        if let Some((status, body, fetched_at)) = self.robots_db_get(&origin) {
            let p = RobotsPolicy::parse(&body, status);
            let exp = fetched_at + self.robots_ttl_for_status(status);
            self.robots_mem_insert(origin, exp, p.clone());
            return p;
        }
        let mut robots_url = format!("{origin}/robots.txt");
        // Do not pace this request and do not start the host's interval. A robots.txt file must be read
        // before the resource it governs, so pacing the pair adds a second to every new host.
        // Every other request keeps at least 1 s per host between itself and the previous one.
        let mut hdrs = HashMap::new();
        hdrs.insert("User-Agent".into(), USER_AGENT.into());
        let mut final_pair = (0i64, String::new());
        for hop in 0..=MAX_ROBOTS_REDIRECTS {
            if validate_fetch_url(&robots_url).is_err() {
                final_pair = (0, String::new());
                break;
            }
            let resp = {
                let _perm = self.sem.acquire().await.unwrap();
                self.transport
                    .get_capped(
                        &robots_url,
                        &hdrs,
                        Duration::from_secs(20),
                        MAX_ROBOTS_BYTES,
                    )
                    .await
            };
            match resp {
                Ok(r) => {
                    self.stats.requests.fetch_add(1, Ordering::Relaxed);
                    self.stats
                        .bytes
                        .fetch_add(r.body.len() as u64, Ordering::Relaxed);
                    if matches!(r.status, 301 | 302 | 303 | 307 | 308)
                        && let Some(loc) = r.headers.get("location")
                    {
                        if hop >= MAX_ROBOTS_REDIRECTS {
                            final_pair = (0, String::new());
                            break;
                        }
                        let next = Url::parse(&robots_url)
                            .ok()
                            .and_then(|u| u.join(loc).ok())
                            .map(|u| u.to_string());
                        let Some(next_url) = next else {
                            final_pair = (0, String::new());
                            break;
                        };
                        if validate_fetch_url(&next_url).is_err() {
                            final_pair = (0, String::new());
                            break;
                        }
                        robots_url = next_url;
                        continue;
                    }
                    let txt = decode_body_capped(&r.body, &r.headers, MAX_ROBOTS_BYTES);
                    final_pair = (r.status as i64, txt);
                    break;
                }
                Err(_) => {
                    final_pair = (0, String::new());
                    break;
                }
            }
        }
        let (status, body) = final_pair;
        let fetched_at = now_epoch();
        self.robots_db_set(&origin, status, &body, fetched_at);
        let policy = RobotsPolicy::parse(&body, status);
        let exp = fetched_at + self.robots_ttl_for_status(status);
        self.robots_mem_insert(origin, exp, policy.clone());
        policy
    }

    pub async fn get(&self, url: &str, opts: GetOpts) -> FetchResult {
        let t0 = Instant::now();
        let mut out = FetchResult {
            final_url: url.to_string(),
            status: None,
            status_tag: "ERR".to_string(),
            body: Vec::new(),
            text: String::new(),
            headers: HashMap::new(),
            error: None,
            from_cache: false,
            not_modified: false,
            robots_allowed: None,
            robots_skipped: false,
            elapsed_ms: 0.0,
        };
        if let Err(err) = validate_fetch_url(url) {
            out.error = Some(err);
            out.status_tag = "blocked".to_string();
            out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            return out;
        }
        let mut crawl_delay = None;
        if opts.check_robots {
            let policy = self.robots_policy(url).await;
            let allowed = policy.allowed(url);
            out.robots_allowed = Some(allowed);
            crawl_delay = policy.crawl_delay_s;
            if !allowed {
                self.stats.robots_skips.fetch_add(1, Ordering::Relaxed);
                out.robots_skipped = true;
                out.status_tag = "robots-denied".to_string();
                out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                return out;
            }
        }

        let mut stale: Option<(i64, HashMap<String, String>, Vec<u8>)> = None;
        if opts.use_cache {
            if let Some((status, hdrs, body)) = self.cache_get(url, Some(self.cache_ttl)) {
                self.stats.cache_hits.fetch_add(1, Ordering::Relaxed);
                out.status = Some(status as u16);
                out.status_tag = status.to_string();
                out.text = decode_body(&body, &hdrs);
                out.body = body;
                out.headers = hdrs;
                out.from_cache = true;
                out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                return out;
            }
            if opts.conditional {
                stale = self.cache_get(url, None);
            }
        }

        let mut req_headers = HashMap::new();
        req_headers.insert("User-Agent".into(), USER_AGENT.into());
        if let Some((_, ref old_hdrs, _)) = stale {
            let etag = old_hdrs.get("etag");
            let last_mod = old_hdrs.get("last-modified");
            if let Some(e) = etag {
                req_headers.insert("If-None-Match".into(), e.clone());
            }
            if let Some(lm) = last_mod {
                req_headers.insert("If-Modified-Since".into(), lm.clone());
            }
            if etag.is_none() && last_mod.is_none() {
                stale = None;
            }
        }

        let mut current_url = url.to_string();
        let mut current_origin = origin_of(&current_url);
        let timeout_s = if opts.timeout_s.is_finite() {
            opts.timeout_s.max(1.0)
        } else {
            25.0
        };
        let timeout = Duration::from_secs_f64(timeout_s);
        let mut hops = 0usize;

        'redirect: loop {
            let host = host_of(&current_url);
            out.final_url = current_url.clone();
            for attempt in 0..=opts.retries {
                self.limiter.wait(&host, crawl_delay).await;
                let resp = {
                    let _perm = self.sem.acquire().await.unwrap();
                    self.transport
                        .get_capped(&current_url, &req_headers, timeout, MAX_BODY_BYTES)
                        .await
                };
                let raw = match resp {
                    Ok(r) => r,
                    Err(err) => {
                        let non_retryable = err.starts_with("response body exceeds limit")
                            || err.contains("blocked")
                            || err.contains("not public")
                            || err.contains("disallowed scheme");
                        out.error = Some(err.chars().take(200).collect());
                        out.status = None;
                        out.status_tag = "ERR".to_string();
                        if !non_retryable && attempt < opts.retries {
                            self.stats.retries.fetch_add(1, Ordering::Relaxed);
                            let jitter: f64 = rand::rng().random_range(0.75..=1.0);
                            let wait = (1.0 + attempt as f64) * jitter;
                            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                            continue;
                        }
                        out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        return out;
                    }
                };

                if matches!(raw.status, 301 | 302 | 303 | 307 | 308)
                    && let Some(loc) = raw.headers.get("location")
                {
                    self.stats.requests.fetch_add(1, Ordering::Relaxed);
                    self.stats
                        .bytes
                        .fetch_add(raw.body.len() as u64, Ordering::Relaxed);
                    if hops >= MAX_REDIRECTS {
                        out.status = Some(raw.status);
                        out.status_tag = "ERR".to_string();
                        out.error = Some("too many redirects".to_string());
                        out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        return out;
                    }
                    let next_url = match Url::parse(&current_url).and_then(|u| u.join(loc)) {
                        Ok(u) => u.to_string(),
                        Err(e) => {
                            out.status = Some(raw.status);
                            out.status_tag = "ERR".to_string();
                            out.error = Some(format!("invalid redirect: {e}"));
                            out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            return out;
                        }
                    };
                    if let Err(err) = validate_fetch_url(&next_url) {
                        out.status = Some(raw.status);
                        out.status_tag = "blocked".to_string();
                        out.final_url = next_url;
                        out.error = Some(err);
                        out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        return out;
                    }
                    let next_origin = origin_of(&next_url);
                    if next_origin != current_origin {
                        req_headers.remove("If-None-Match");
                        req_headers.remove("If-Modified-Since");
                        stale = None;
                        current_origin = next_origin;
                    }
                    if opts.check_robots {
                        let policy = self.robots_policy(&next_url).await;
                        let allowed = policy.allowed(&next_url);
                        out.robots_allowed = Some(allowed);
                        crawl_delay = policy.crawl_delay_s;
                        if !allowed {
                            self.stats.robots_skips.fetch_add(1, Ordering::Relaxed);
                            out.robots_skipped = true;
                            out.final_url = next_url;
                            out.status = None;
                            out.status_tag = "robots-denied".to_string();
                            out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                            return out;
                        }
                    }
                    hops += 1;
                    current_url = next_url;
                    continue 'redirect;
                }

                if raw.status == 304
                    && let Some((_, old_hdrs, old_body)) = stale
                {
                    self.stats.requests.fetch_add(1, Ordering::Relaxed);
                    self.cache_touch(url);
                    out.status = Some(200);
                    out.status_tag = "200".to_string();
                    out.text = decode_body(&old_body, &old_hdrs);
                    out.body = old_body;
                    out.headers = old_hdrs;
                    out.from_cache = true;
                    out.not_modified = true;
                    out.final_url = raw.final_url;
                    out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    return out;
                }

                self.stats.requests.fetch_add(1, Ordering::Relaxed);
                self.stats
                    .bytes
                    .fetch_add(raw.body.len() as u64, Ordering::Relaxed);
                out.error = None;
                out.status = Some(raw.status);
                out.status_tag = raw.status.to_string();
                out.text = decode_body(&raw.body, &raw.headers);
                out.body = raw.body;
                out.headers = raw.headers;
                out.final_url = raw.final_url;

                if matches!(raw.status, 429 | 500 | 502 | 503 | 504) && attempt < opts.retries {
                    let ra = retry_after_seconds(
                        out.headers.get("retry-after").map(String::as_str),
                        now_epoch(),
                    );
                    let wait = if let (Some(secs), true) = (ra, matches!(raw.status, 429 | 503)) {
                        secs.clamp(1.0, MAX_BACKOFF_S)
                    } else {
                        let jitter: f64 = rand::rng().random_range(0.75..=1.0);
                        (2.0 * (attempt + 1) as f64 * jitter).min(MAX_BACKOFF_S)
                    };
                    self.stats.retries.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                    continue;
                }
                break 'redirect;
            }
            break 'redirect;
        }

        if out.status == Some(200) && opts.use_cache {
            self.cache_set(url, 200, &out.headers, &out.body);
        }
        out.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockTransport {
        responses: Mutex<HashMap<String, Vec<RawResponse>>>,
        calls: AtomicUsize,
    }

    type MockEntry<'a> = (&'a str, u16, &'a str, Vec<(&'a str, &'a str)>);

    impl MockTransport {
        fn new(entries: Vec<MockEntry>) -> Self {
            let mut map: HashMap<String, Vec<RawResponse>> = HashMap::new();
            for (u, st, body, hdrs) in entries {
                let mut h = HashMap::new();
                for (k, v) in hdrs {
                    h.insert(k.to_ascii_lowercase(), v.to_string());
                }
                map.entry(u.to_string()).or_default().push(RawResponse {
                    status: st,
                    body: body.as_bytes().to_vec(),
                    headers: h,
                    final_url: u.to_string(),
                });
            }
            Self {
                responses: Mutex::new(map),
                calls: AtomicUsize::new(0),
            }
        }
    }

    impl Transport for MockTransport {
        fn get<'a>(
            &'a self,
            url: &'a str,
            _headers: &'a HashMap<String, String>,
            _timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                let mut guard = self
                    .responses
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let queue = guard.get_mut(url);
                if let Some(q) = queue
                    && !q.is_empty()
                {
                    let item = if q.len() > 1 {
                        q.remove(0)
                    } else {
                        RawResponse {
                            status: q[0].status,
                            body: q[0].body.clone(),
                            headers: q[0].headers.clone(),
                            final_url: q[0].final_url.clone(),
                        }
                    };
                    return Ok(item);
                }
                Ok(RawResponse {
                    status: 404,
                    body: Vec::new(),
                    headers: HashMap::new(),
                    final_url: url.to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn enforces_robots_and_conditional_304() {
        let dir = std::env::temp_dir().join(format!("magnet-http-{}", rand::rng().random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("fetch.sqlite");
        let transport = MockTransport::new(vec![
            (
                "https://example.test/robots.txt",
                200,
                "User-agent: *\nDisallow: /private/\nCrawl-delay: 0.05\n",
                vec![],
            ),
            (
                "https://example.test/ok",
                200,
                "hello world",
                vec![("etag", "\"v1\"")],
            ),
            ("https://example.test/ok", 304, "", vec![]),
        ]);
        let fetcher = Fetcher::with_transport(&db, Box::new(transport), 4, 0.0).unwrap();

        let denied = fetcher
            .get("https://example.test/private/x", GetOpts::default())
            .await;
        assert!(denied.robots_skipped);

        let ok1 = fetcher
            .get("https://example.test/ok", GetOpts::default())
            .await;
        assert!(ok1.ok());
        assert_eq!(ok1.text, "hello world");

        {
            let conn = fetcher.conn.lock().unwrap_or_else(PoisonError::into_inner);
            conn.execute("UPDATE http_cache SET fetched_at = 0", [])
                .unwrap();
        }
        let ok2 = fetcher
            .get(
                "https://example.test/ok",
                GetOpts {
                    conditional: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(ok2.ok());
        assert!(ok2.not_modified);
        assert_eq!(ok2.text, "hello world");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn robots_403_denies_all_and_html_allows() {
        let p403 = RobotsPolicy::parse("Forbidden", 403);
        assert!(!p403.allowed("https://example.test/anything"));

        let phtml = RobotsPolicy::parse("<html><body>Not found</body></html>", 404);
        assert!(phtml.allowed("https://example.test/anything"));
    }

    struct RecordingTransport {
        inner: MockTransport,
        seen_headers: Mutex<Vec<(String, HashMap<String, String>)>>,
    }

    impl Transport for RecordingTransport {
        fn get<'a>(
            &'a self,
            url: &'a str,
            headers: &'a HashMap<String, String>,
            timeout: Duration,
        ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>> {
            self.seen_headers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((url.to_string(), headers.clone()));
            self.inner.get(url, headers, timeout)
        }
    }

    fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("magnet-http-{tag}-{}", rand::rng().random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("fetch.sqlite");
        (dir, db)
    }

    #[test]
    fn is_public_ip_rejects_internal_and_special_ranges() {
        for blocked in [
            "127.0.0.1",
            "127.0.0.2",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "0.1.2.3",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "::127.0.0.1",
            "::169.254.169.254",
            "fc00::1",
            "fdaa::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::169.254.169.254",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {blocked} to be blocked");
        }
        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.128.0.1",
            "2606:2800:220:1:248:1893:25c8:1946",
            "64:ff9b::8.8.8.8",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "expected {allowed} to be public");
        }
        for bad_url in [
            "http://localhost/",
            "http://localhost./",
            "http://sub.localhost/",
            "http://app.internal/",
            "http://app.internal./",
            "http://127.0.0.1/",
            "http://[::ffff:169.254.169.254]/",
            "http://[fdaa::1]/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "file:///etc/passwd",
            "ftp://example.com/",
        ] {
            assert!(
                validate_fetch_url(bad_url).is_err(),
                "expected {bad_url} to be rejected"
            );
        }
        assert!(validate_fetch_url("https://example.com/path").is_ok());
    }

    #[tokio::test]
    async fn redirects_recheck_ssrf_robots_and_strip_conditional_headers() {
        let (dir, db) = temp_db("redir");
        let seen = Arc::new(RecordingTransport {
            inner: MockTransport::new(vec![
                (
                    "https://a.test/robots.txt",
                    200,
                    "User-agent: *\nAllow: /\n",
                    vec![],
                ),
                (
                    "https://b.test/robots.txt",
                    200,
                    "User-agent: *\nDisallow: /secret\n",
                    vec![],
                ),
                (
                    "https://c.test/robots.txt",
                    200,
                    "User-agent: *\nAllow: /\n",
                    vec![],
                ),
                (
                    "https://a.test/to-ssrf",
                    302,
                    "",
                    vec![("location", "http://169.254.169.254/latest/meta-data")],
                ),
                (
                    "https://a.test/to-robots",
                    302,
                    "",
                    vec![("location", "https://b.test/secret")],
                ),
                (
                    "https://a.test/to-c",
                    302,
                    "",
                    vec![("location", "https://c.test/final")],
                ),
                ("https://c.test/final", 200, "ok final", vec![]),
            ]),
            seen_headers: Mutex::new(Vec::new()),
        });
        // Wrap Arc via thin delegating struct so we can inspect seen_headers.
        struct SharedTransport(Arc<RecordingTransport>);
        impl Transport for SharedTransport {
            fn get<'a>(
                &'a self,
                url: &'a str,
                headers: &'a HashMap<String, String>,
                timeout: Duration,
            ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>>
            {
                self.0.get(url, headers, timeout)
            }
        }
        let fetcher =
            Fetcher::with_transport(&db, Box::new(SharedTransport(seen.clone())), 4, 0.0).unwrap();

        let ssrf = fetcher
            .get("https://a.test/to-ssrf", GetOpts::default())
            .await;
        assert_eq!(ssrf.status_tag, "blocked");
        assert!(ssrf.error.is_some());

        let denied = fetcher
            .get("https://a.test/to-robots", GetOpts::default())
            .await;
        assert!(denied.robots_skipped);
        assert_eq!(denied.status_tag, "robots-denied");

        // Seed stale cache for a.test/to-c with ETag + Last-Modified.
        {
            let mut old_hdrs = HashMap::new();
            old_hdrs.insert("etag".into(), "\"v1\"".into());
            old_hdrs.insert(
                "last-modified".into(),
                "Wed, 01 Jan 2025 00:00:00 GMT".into(),
            );
            fetcher.cache_set("https://a.test/to-c", 200, &old_hdrs, b"stale");
            let conn = fetcher.conn.lock().unwrap_or_else(PoisonError::into_inner);
            conn.execute("UPDATE http_cache SET fetched_at = 0", [])
                .unwrap();
        }
        let ok = fetcher
            .get(
                "https://a.test/to-c",
                GetOpts {
                    conditional: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(ok.ok());
        assert_eq!(ok.text, "ok final");
        let recorded = seen
            .seen_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let a_hdrs = &recorded
            .iter()
            .find(|(u, _)| u == "https://a.test/to-c")
            .unwrap()
            .1;
        assert!(a_hdrs.contains_key("If-None-Match"));
        let c_hdrs = &recorded
            .iter()
            .find(|(u, _)| u == "https://c.test/final")
            .unwrap()
            .1;
        assert!(!c_hdrs.contains_key("If-None-Match"));
        assert!(!c_hdrs.contains_key("If-Modified-Since"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stops_after_max_redirects() {
        let (dir, db) = temp_db("loop");
        let mut entries = vec![(
            "https://loop.test/robots.txt".to_string(),
            200,
            String::new(),
            vec![],
        )];
        for i in 0..=12 {
            entries.push((
                format!("https://loop.test/r{i}"),
                302,
                String::new(),
                vec![("location", format!("https://loop.test/r{}", i + 1))],
            ));
        }
        let mut map: HashMap<String, Vec<RawResponse>> = HashMap::new();
        for (u, st, body, hdrs) in entries {
            let mut h = HashMap::new();
            for (k, v) in hdrs {
                h.insert(k.to_string(), v);
            }
            map.entry(u.clone()).or_default().push(RawResponse {
                status: st,
                body: body.into_bytes(),
                headers: h,
                final_url: u,
            });
        }
        let transport = MockTransport {
            responses: Mutex::new(map),
            calls: AtomicUsize::new(0),
        };
        let fetcher = Fetcher::with_transport(&db, Box::new(transport), 4, 0.0).unwrap();
        let res = fetcher
            .get("https://loop.test/r0", GetOpts::default())
            .await;
        assert_eq!(res.status_tag, "ERR");
        assert_eq!(res.error.as_deref(), Some("too many redirects"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_body_caps_gzip_bombs() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&vec![b'A'; 2 * 1024 * 1024]).unwrap();
        let bomb = enc.finish().unwrap();
        let hdrs = HashMap::new();
        assert_eq!(decode_body_capped(&bomb, &hdrs, 64 * 1024), "");

        let mut small_enc = GzEncoder::new(Vec::new(), Compression::default());
        small_enc.write_all(b"hello gzip").unwrap();
        let small = small_enc.finish().unwrap();
        assert_eq!(decode_body_capped(&small, &hdrs, 64 * 1024), "hello gzip");
    }

    #[test]
    fn parse_crawl_delay_handles_malformed_and_adjacent_groups() {
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: inf\n", ROBOTS_AGENT),
            None
        );
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: NaN\n", ROBOTS_AGENT),
            None
        );
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: -5\n", ROBOTS_AGENT),
            None
        );
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: 0\n", ROBOTS_AGENT),
            None
        );
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: 1e20\n", ROBOTS_AGENT),
            Some(30.0)
        );
        assert_eq!(
            parse_crawl_delay("User-agent: *\nCrawl-delay: 999\n", ROBOTS_AGENT),
            Some(30.0)
        );
        assert_eq!(
            parse_crawl_delay("User-agent:\nCrawl-delay: 10\n", ROBOTS_AGENT),
            None
        );
        assert_eq!(
            parse_crawl_delay(
                "User-agent: KrikoMagnet\nDisallow: /a\nUser-agent: OtherBot\nCrawl-delay: 10\n",
                ROBOTS_AGENT,
            ),
            None
        );
        assert_eq!(
            parse_crawl_delay(
                "User-agent: *\nCrawl-delay: 1\nUser-agent: KrikoMagnet\nCrawl-delay: 5\n",
                ROBOTS_AGENT,
            ),
            Some(5.0)
        );
    }

    #[tokio::test]
    async fn robots_mem_enforces_negative_ttl_and_prune_clears_idle_state() {
        let (dir, db) = temp_db("robots-ttl");
        let transport = MockTransport::new(vec![
            ("https://flaky.test/robots.txt", 500, "err", vec![]),
            (
                "https://flaky.test/robots.txt",
                200,
                "User-agent: *\nAllow: /\n",
                vec![],
            ),
        ]);
        let fetcher = Fetcher::with_transport(&db, Box::new(transport), 4, 0.01).unwrap();
        let p1 = fetcher.robots_policy("https://flaky.test/page").await;
        assert!(!p1.allowed("https://flaky.test/page"));

        // Verify negative TTL was set to ~300s, not 24h.
        let exp = fetcher
            .robots_mem
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get("https://flaky.test")
            .unwrap()
            .0;
        let remaining = exp - now_epoch();
        assert!(remaining <= ROBOTS_NEG_TTL + 5.0 && remaining > 0.0);

        // Expire negative entry in both memory and SQLite.
        {
            let mut mem = fetcher
                .robots_mem
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            mem.get_mut("https://flaky.test").unwrap().0 = 0.0;
        }
        {
            let conn = fetcher.conn.lock().unwrap_or_else(PoisonError::into_inner);
            conn.execute(
                "UPDATE robots SET fetched_at = ?1 WHERE origin = 'https://flaky.test'",
                params![now_epoch() - ROBOTS_NEG_TTL - 10.0],
            )
            .unwrap();
        }
        fetcher.limiter.wait("idle.test", None).await;
        let rep = fetcher.prune(3600.0, 0, false);
        assert_eq!(rep.robots, 1);
        assert!(
            fetcher
                .robots_mem
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
        assert!(
            fetcher
                .robots_locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_empty()
        );
        let p2 = fetcher.robots_policy("https://flaky.test/page").await;
        assert!(p2.allowed("https://flaky.test/page"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reqwest_transport_caps_streaming_body_and_blocks_loopback() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let chunk = vec![b'x'; 2048];
                let hdr = format!("{:x}\r\n", chunk.len());
                for _ in 0..10 {
                    if sock.write_all(hdr.as_bytes()).await.is_err()
                        || sock.write_all(&chunk).await.is_err()
                        || sock.write_all(b"\r\n").await.is_err()
                    {
                        break;
                    }
                }
                let _ = sock.write_all(b"0\r\n\r\n").await;
            }
        });

        let url = format!("http://{addr}/big");
        let strict = ReqwestTransport::new().unwrap();
        let blocked = strict
            .get_capped(&url, &HashMap::new(), Duration::from_secs(5), 4096)
            .await;
        assert!(blocked.is_err());

        let loopback = ReqwestTransport::new_allowing_loopback().unwrap();
        let err = loopback
            .get_capped(&url, &HashMap::new(), Duration::from_secs(5), 4096)
            .await;
        let msg = err.err().expect("expected body limit error");
        assert!(msg.contains("exceeds limit"), "got: {msg}");
        let _ = server.await;
    }
}
