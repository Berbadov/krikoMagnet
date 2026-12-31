use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use url::Url;

use crate::confidence::{assess, says_whats_wrong};
use crate::discover::{
    Candidate, CircuitBreaker, DiscoveryResult, SitemapMem, base_domain, discover,
    health_query_for, run_site, to_rank_inputs,
};
use crate::extract::{SOFT_MIN_CHARS, classify_fetch, extract_text};
use crate::http::{Fetcher, GetOpts, now_epoch};
use crate::index::SiteIndex;
use crate::learn::{
    Hints, LearnConfig, LearnStore, LearnedUrl, grow, sanitize_url, site_for_url, today,
};
use crate::log;
use crate::planner::{Registry, load_registry, load_tranco};
use crate::ranker::{QuerySignals, rank_docs};
use crate::scout::SourceTrustStore;
use crate::text::{ranker_query, sha16, unslug};

pub const QUERY_TTL_S: f64 = 6.0 * 3600.0;
pub const CONTENT_TTL_S: f64 = 7.0 * 24.0 * 3600.0;

/// Increase when routing changes what a query returns. Old cached results then expire.
const QUERY_CACHE_GEN: u32 = 5;

/// Identity of the binary that answers the query: its size and modification time.
/// The cache outlives the build. Without this, a rebuilt engine serves the answers of the previous build.
/// `QUERY_CACHE_GEN` covers deliberate routing changes. This covers everything else.
fn build_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::env::current_exe()
            .and_then(|exe| exe.metadata())
            .ok()
            .and_then(|m| m.modified().ok())
            .map(|t| {
                let since = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                format!("{}.{:09}", since.as_secs(), since.subsec_nanos())
            })
            .unwrap_or_default()
    })
}

fn registry_fingerprint(reg: &Registry) -> String {
    let mut sites: Vec<&crate::planner::Site> = reg.sites.iter().collect();
    sites.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.domain.cmp(&b.domain)));
    let mut skipped: Vec<&str> = reg.skipped.iter().map(|s| s.domain.as_str()).collect();
    skipped.sort();
    sha16(&format!(
        "v={}|sites={sites:?}|open_web={:?}|skipped={skipped:?}",
        reg.version, reg.open_web
    ))
}

fn query_key(registry_fp: &str, k: usize, query: &str) -> String {
    sha16(&format!(
        "{registry_fp}|g{QUERY_CACHE_GEN}|{}|{k}|{query}",
        build_id()
    ))
}

pub struct PipelineCache {
    conn: Mutex<Connection>,
    pub query_ttl: f64,
    pub content_ttl: f64,
}

impl PipelineCache {
    pub fn default_path() -> PathBuf {
        PathBuf::from("data").join("pipeline_cache.sqlite")
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let conn = Connection::open(path).map_err(|e| format!("open pipeline cache: {e}"))?;
        conn.execute_batch(
            "PRAGMA auto_vacuum=INCREMENTAL;
             PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=30000;
             CREATE TABLE IF NOT EXISTS cache(
                 url_hash TEXT, query_hash TEXT, url TEXT, domain TEXT,
                 markdown TEXT, status TEXT, fetched_at REAL,
                 PRIMARY KEY(url_hash, query_hash));
             CREATE TABLE IF NOT EXISTS qcache(
                 query_hash TEXT PRIMARY KEY, payload TEXT, cached_at REAL);",
        )
        .map_err(|e| format!("init pipeline cache: {e}"))?;
        Ok(Self {
            conn: Mutex::new(conn),
            query_ttl: QUERY_TTL_S,
            content_ttl: CONTENT_TTL_S,
        })
    }

    pub fn get_query(&self, query_hash: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let row: Option<(String, f64)> = conn
            .query_row(
                "SELECT payload, cached_at FROM qcache WHERE query_hash=?1",
                params![query_hash],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (payload, cached_at) = row?;
        if self.query_ttl >= 0.0 && now_epoch() - cached_at > self.query_ttl {
            return None;
        }
        Some(payload)
    }

    pub fn set_query(&self, query_hash: &str, payload: &str) {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO qcache(query_hash, payload, cached_at) VALUES (?1,?2,?3)",
            params![query_hash, payload, now_epoch()],
        );
    }

    pub fn get_content(&self, url_hash: &str, query_hash: &str) -> Option<(String, String)> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let row: Option<(String, String, f64)> = conn
            .query_row(
                "SELECT markdown, status, fetched_at FROM cache WHERE url_hash=?1 AND query_hash=?2",
                params![url_hash, query_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (md, status, fetched_at) = row?;
        if self.content_ttl >= 0.0 && now_epoch() - fetched_at > self.content_ttl {
            return None;
        }
        Some((md, status))
    }

    pub fn set_content(
        &self,
        url_hash: &str,
        query_hash: &str,
        url: &str,
        domain: &str,
        markdown: &str,
        status: &str,
    ) {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute(
            "INSERT OR REPLACE INTO cache(url_hash,query_hash,url,domain,markdown,status,fetched_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![url_hash, query_hash, url, domain, markdown, status, now_epoch()],
        );
    }

    pub fn clear_queries(&self) {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = conn.execute("DELETE FROM qcache", []);
    }

    pub fn prune(&self, vacuum: bool) -> (usize, usize) {
        let now = now_epoch();
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let queries = conn
            .execute(
                "DELETE FROM qcache WHERE cached_at < ?1",
                params![now - self.query_ttl],
            )
            .unwrap_or(0);
        let pages = conn
            .execute(
                "DELETE FROM cache WHERE fetched_at < ?1",
                params![now - self.content_ttl],
            )
            .unwrap_or(0);
        let compact = if vacuum {
            "VACUUM; PRAGMA wal_checkpoint(TRUNCATE);"
        } else {
            "PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);"
        };
        let _ = conn.execute_batch(compact);
        (queries, pages)
    }
}

#[derive(Clone, Copy)]
pub struct PruneConfig {
    pub fetch_max_age_s: f64,
    pub fetch_max_bytes: u64,
    pub interval_mins: f64,
}

impl PruneConfig {
    pub fn from_env() -> Self {
        Self {
            fetch_max_age_s: crate::env_num("MAGNET_FETCH_CACHE_TTL_HOURS", 168.0) * 3600.0,
            fetch_max_bytes: crate::env_num("MAGNET_FETCH_CACHE_MAX_MB", 512u64) * 1024 * 1024,
            interval_mins: crate::env_num("MAGNET_PRUNE_MINS", 60.0),
        }
    }
}

pub fn prune_storage(
    fetcher: &Fetcher,
    cache: &PipelineCache,
    learn: Option<&LearnStore>,
    cfg: &PruneConfig,
    vacuum: bool,
) -> Value {
    let t0 = Instant::now();
    let fetch = fetcher.prune(cfg.fetch_max_age_s, cfg.fetch_max_bytes, vacuum);
    let (queries, pages) = cache.prune(vacuum);
    let learned = learn.map(|l| l.prune(today()));
    json!({
        "event": "prune",
        "fetch_cache": fetch,
        "query_cache_expired": queries,
        "content_cache_expired": pages,
        "learned": learned,
        "ms": t0.elapsed().as_millis() as u64,
    })
}

pub fn spawn_pruner(searcher: Arc<Searcher>, cfg: PruneConfig) {
    tokio::spawn(async move {
        loop {
            let s = searcher.clone();
            let run = move || prune_storage(&s.fetcher, &s.cache, s.learn.as_deref(), &cfg, false);
            if let Ok(report) = tokio::task::spawn_blocking(run).await {
                log::emit(log::Level::Info, report);
            }
            if let Some(report) = searcher.grow_from_learned().await
                && ["indexed", "skipped", "scout_queued"]
                    .iter()
                    .any(|k| report[k] != 0)
            {
                log::emit(log::Level::Info, report);
            }
            if !cfg.interval_mins.is_finite() || cfg.interval_mins <= 0.0 {
                break;
            }
            let wait_mins = cfg.interval_mins.min(24.0 * 60.0 * 30.0);
            tokio::time::sleep(Duration::from_secs_f64(wait_mins * 60.0)).await;
        }
    });
}

pub struct SearchConfig {
    pub registry_path: PathBuf,
    pub tranco_path: PathBuf,
    pub index_path: Option<PathBuf>,
    pub cache_path: PathBuf,
    pub fetch_cache_path: PathBuf,
    pub sources_path: PathBuf,
    pub learn_path: PathBuf,
    pub page_budget_ms: u64,
    pub max_sites: usize,
    pub per_domain_limit: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            registry_path: PathBuf::from("registry.yaml"),
            tranco_path: PathBuf::from("data").join("tranco_top100k.txt"),
            index_path: Some(SiteIndex::default_path()),
            cache_path: PipelineCache::default_path(),
            fetch_cache_path: Fetcher::default_cache_path(),
            sources_path: SourceTrustStore::default_path(),
            learn_path: LearnStore::default_path(),
            page_budget_ms: 0,
            max_sites: 6,
            per_domain_limit: 2,
        }
    }
}

pub struct Searcher {
    pub registry: Registry,
    pub registry_fp: String,
    pub tranco: HashMap<String, u32>,
    pub index: Option<Arc<SiteIndex>>,
    pub fetcher: Arc<Fetcher>,
    pub cache: Arc<PipelineCache>,
    pub trust: Option<Arc<SourceTrustStore>>,
    pub learn: Option<Arc<LearnStore>>,
    pub breaker: Arc<CircuitBreaker>,
    pub sitemap_mem: Arc<SitemapMem>,
    pub page_budget_ms: u64,
    pub max_sites: usize,
    pub per_domain_limit: usize,
    pub started: Instant,
    fetch_cache_path: PathBuf,
    cache_path: PathBuf,
    grow_tried: Mutex<HashSet<String>>,
}

fn file_bytes(path: &Path) -> u64 {
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    [path, wal.as_path()]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum()
}

impl Searcher {
    pub fn storage_bytes(&self) -> Vec<(&'static str, u64)> {
        let mut out = vec![
            ("fetch_cache", file_bytes(&self.fetch_cache_path)),
            ("pipeline_cache", file_bytes(&self.cache_path)),
        ];
        if let Some(ref idx) = self.index {
            out.push(("site_index", file_bytes(&idx.path)));
        }
        if let Some(ref l) = self.learn {
            out.push(("learn", file_bytes(&l.path)));
        }
        out
    }

    pub fn open(cfg: SearchConfig) -> Result<Self, String> {
        let registry = load_registry(&cfg.registry_path)?;
        let registry_fp = registry_fingerprint(&registry);
        let tranco = load_tranco(&cfg.tranco_path);
        let index = match cfg.index_path {
            Some(ref p) => Some(Arc::new(SiteIndex::open_pool(
                p,
                crate::env_num("MAGNET_DB_READERS", 4),
            )?)),
            None => None,
        };
        let fetcher = Arc::new(Fetcher::open(&cfg.fetch_cache_path)?);
        let cache = Arc::new(PipelineCache::open(&cfg.cache_path)?);
        let trust = SourceTrustStore::open(&cfg.sources_path).ok().map(Arc::new);
        let learn = LearnStore::open(&cfg.learn_path, LearnConfig::from_env())
            .ok()
            .map(Arc::new);
        Ok(Self {
            registry,
            registry_fp,
            tranco,
            index,
            fetcher,
            cache,
            trust,
            learn,
            breaker: Arc::new(CircuitBreaker::new(3, 300.0)),
            sitemap_mem: Arc::new(Mutex::new(HashMap::new())),
            page_budget_ms: cfg.page_budget_ms,
            max_sites: cfg.max_sites,
            per_domain_limit: cfg.per_domain_limit,
            started: Instant::now(),
            fetch_cache_path: cfg.fetch_cache_path,
            cache_path: cfg.cache_path,
            grow_tried: Mutex::new(HashSet::new()),
        })
    }

    pub async fn grow_from_learned(&self) -> Option<Value> {
        let learn = self.learn.as_ref()?;
        let queue = learn.path.with_file_name("scout_queue.txt");
        Some(
            grow(
                learn,
                &self.registry,
                self.index.as_deref(),
                &self.fetcher,
                &queue,
                &self.grow_tried,
            )
            .await,
        )
    }

    fn diversify(
        &self,
        ranked_ids: &[(String, f64)],
        orig: &HashMap<String, &Candidate>,
        k: usize,
    ) -> Vec<(String, f64)> {
        let mut chosen = Vec::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut last_domain = String::new();
        let mut run = 0usize;

        for (id, score) in ranked_ids {
            if *score <= 0.0 {
                continue;
            }
            let Some(cand) = orig.get(id) else {
                continue;
            };
            let dom = base_domain(&cand.url);
            if counts.get(&dom).copied().unwrap_or(0) >= self.per_domain_limit {
                continue;
            }
            if dom == last_domain && run >= 2 {
                continue;
            }
            chosen.push((id.clone(), *score));
            *counts.entry(dom.clone()).or_insert(0) += 1;
            if dom == last_domain {
                run += 1;
            } else {
                last_domain = dom;
                run = 1;
            }
            if chosen.len() >= k {
                break;
            }
        }
        if chosen.len() < k {
            for (id, score) in ranked_ids {
                if chosen.len() >= k {
                    break;
                }
                if *score <= 0.0 || chosen.iter().any(|(cid, _)| cid == id) {
                    continue;
                }
                chosen.push((id.clone(), *score));
            }
        }
        chosen
    }

    pub async fn search(
        &self,
        query: &str,
        k: usize,
        fetch_pages: bool,
        budget_override_ms: Option<u64>,
        hints: &Hints,
    ) -> Value {
        let t0 = Instant::now();
        let qh = query_key(&self.registry_fp, k, query);
        let cacheable = fetch_pages && hints.is_empty();
        if cacheable
            && let Some(cached_raw) = {
                let cache = self.cache.clone();
                let key = qh.clone();
                tokio::task::spawn_blocking(move || cache.get_query(&key))
                    .await
                    .ok()
                    .flatten()
            }
            && let Ok(mut payload) = serde_json::from_str::<Value>(&cached_raw)
        {
            let ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
            if let Some(arr) = payload["results"].as_array_mut() {
                for r in arr {
                    r["cache_hit"] = json!(true);
                    r["latency_ms"] = json!(ms);
                }
            }
            payload["elapsed_ms"] = json!(ms);
            payload["query_cache_hit"] = json!(true);
            let verdict = assess(
                query,
                payload["results"].as_array().map_or(&[], Vec::as_slice),
                true,
            );
            merge(&mut payload, verdict);
            return payload;
        }

        let f_req0 = self
            .fetcher
            .stats
            .requests
            .load(std::sync::atomic::Ordering::Relaxed);
        let f_bytes0 = self
            .fetcher
            .stats
            .bytes
            .load(std::sync::atomic::Ordering::Relaxed);
        let f_rob0 = self
            .fetcher
            .stats
            .robots_skips
            .load(std::sync::atomic::Ordering::Relaxed);

        let trust_map = match self.trust {
            Some(ref t) => {
                let t = t.clone();
                tokio::task::spawn_blocking(move || t.trust_map())
                    .await
                    .unwrap_or_default()
            }
            None => HashMap::new(),
        };
        let mut disc: DiscoveryResult = discover(
            query,
            &self.registry,
            &self.tranco,
            &self.fetcher,
            self.index.as_ref(),
            &self.breaker,
            &self.sitemap_mem,
            &trust_map,
            self.max_sites,
            160,
        )
        .await;

        let disc_fetches = self
            .fetcher
            .stats
            .requests
            .load(std::sync::atomic::Ordering::Relaxed)
            - f_req0;
        let disc_bytes = self
            .fetcher
            .stats
            .bytes
            .load(std::sync::atomic::Ordering::Relaxed)
            - f_bytes0;
        let disc_rob = self
            .fetcher
            .stats
            .robots_skips
            .load(std::sync::atomic::Ordering::Relaxed)
            - f_rob0;

        let (boosts, learned) = match self.learn {
            Some(ref l) => {
                let l = l.clone();
                let q = query.to_string();
                tokio::task::spawn_blocking(move || l.boosts(&q))
                    .await
                    .unwrap_or_default()
            }
            None => Default::default(),
        };
        let injected = self.inject_learned(&mut disc.candidates, learned);

        let rank_inputs = to_rank_inputs(&disc.candidates);
        let r_query = ranker_query(query);
        let signals = QuerySignals::from_query(query);
        let ranked = rank_docs(&r_query, &rank_inputs, &self.tranco, now_epoch(), &signals);
        let orig: HashMap<String, &Candidate> = disc
            .candidates
            .iter()
            .enumerate()
            .map(|(i, c)| (format!("c{i:04}"), c))
            .collect();
        let mut pairs: Vec<(String, f64)> = ranked
            .into_iter()
            .map(|r| {
                let f = orig.get(&r.id).map_or(1.0, |c| {
                    let lang = site_for_url(&self.registry, &c.url).map(|s| s.language.as_str());
                    boosts.factor(&c.url) * hints.factor(&base_domain(&c.url), lang)
                });
                (r.id, r.score * f)
            })
            .collect();
        pairs.sort_by(|a, b| b.1.total_cmp(&a.1));
        let chosen = self.diversify(&pairs, &orig, k);

        let mut results: Vec<Value> = Vec::new();
        let mut to_fetch: Vec<(String, &Candidate, f64)> = Vec::new();
        let mut p_fetches = 0u64;
        let mut p_bytes = 0u64;
        let mut p_rob = 0u64;
        let mut timed_out = false;

        if !fetch_pages {
            for (cid, score) in chosen {
                if let Some(cand) = orig.get(&cid) {
                    results.push(make_result(
                        cand,
                        score,
                        "",
                        json!("not-fetched"),
                        t0,
                        false,
                        &cid,
                    ));
                }
            }
        } else {
            for (cid, score) in &chosen {
                let Some(&cand) = orig.get(cid) else { continue };
                let uh = sha16(&cand.url);
                if !cand.body.is_empty() {
                    let dom = url_host(&cand.url);
                    let cache = self.cache.clone();
                    let (uh_c, qh_c, url_c, body_c) =
                        (uh.clone(), qh.clone(), cand.url.clone(), cand.body.clone());
                    let _ = tokio::task::spawn_blocking(move || {
                        cache.set_content(&uh_c, &qh_c, &url_c, &dom, &body_c, "200");
                    })
                    .await;
                    results.push(make_result(
                        cand,
                        *score,
                        &cand.body,
                        json!(200),
                        t0,
                        false,
                        cid,
                    ));
                    continue;
                }
                let cached_content = {
                    let cache = self.cache.clone();
                    let (uh_c, qh_c) = (uh.clone(), qh.clone());
                    tokio::task::spawn_blocking(move || cache.get_content(&uh_c, &qh_c))
                        .await
                        .ok()
                        .flatten()
                };
                if let Some((md, st)) = cached_content {
                    let st_val = st
                        .parse::<u16>()
                        .map(|n| json!(n))
                        .unwrap_or_else(|_| json!(st));
                    results.push(make_result(cand, *score, &md, st_val, t0, true, cid));
                } else {
                    to_fetch.push((cid.clone(), cand, *score));
                }
            }

            if !to_fetch.is_empty() {
                let budget_ms = budget_override_ms.unwrap_or(self.page_budget_ms);
                let remaining_ms = if budget_ms > 0 {
                    budget_ms
                        .saturating_sub((t0.elapsed().as_secs_f64() * 1000.0) as u64)
                        .max(400)
                } else {
                    0
                };
                let urls: Vec<String> = to_fetch.iter().map(|(_, c, _)| c.url.clone()).collect();
                let (mut fetched, batch_timeout) =
                    fetch_many(&self.fetcher, &urls, remaining_ms).await;
                timed_out |= batch_timeout;
                if fetched.is_empty() && budget_ms > 0 && !urls.is_empty() {
                    let (retry_fetched, retry_timeout) =
                        fetch_many(&self.fetcher, &urls[..1], 0).await;
                    fetched = retry_fetched;
                    timed_out |= retry_timeout;
                }
                let mut verdicts: Vec<(String, &'static str)> = Vec::new();
                let mut content_writes: Vec<(String, String, String, String, String)> = Vec::new();
                for (cid, cand, score) in to_fetch {
                    if let Some(fr) = fetched.remove(&cand.url) {
                        if !fr.from_cache {
                            if fr.status_tag != "robots" {
                                p_fetches += 1;
                                p_bytes += fr.html_bytes as u64;
                            }
                            verdicts.push((cand.url.clone(), fr.verdict));
                        }
                        if fr.status_tag == "robots" {
                            p_rob += 1;
                        }
                        let uh = sha16(&cand.url);
                        let dom = url_host(&cand.url);
                        let st_str = fr
                            .status_num
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| fr.status_tag.clone());
                        let clean_md = if fr.verdict == "soft-block" {
                            String::new()
                        } else {
                            fr.markdown.clone()
                        };
                        if st_str != "ERR" && fr.verdict != "soft-block" {
                            content_writes.push((
                                uh,
                                cand.url.clone(),
                                dom,
                                clean_md.clone(),
                                st_str,
                            ));
                        }
                        let st_val = fr
                            .status_num
                            .map(|n| json!(n))
                            .unwrap_or_else(|| json!(fr.status_tag));
                        results.push(make_result(cand, score, &clean_md, st_val, t0, false, &cid));
                    }
                }
                if !verdicts.is_empty()
                    && let Some(ref ts) = self.trust
                {
                    let ts = ts.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        for (u, v) in verdicts {
                            ts.record_fetch_verdict(&u, v);
                        }
                    })
                    .await;
                }
                if !content_writes.is_empty() {
                    let cache = self.cache.clone();
                    let qh_c = qh.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        for (uh, url, dom, md, st) in content_writes {
                            cache.set_content(&uh, &qh_c, &url, &dom, &md, &st);
                        }
                    })
                    .await;
                }
                let order: HashMap<&str, usize> = chosen
                    .iter()
                    .enumerate()
                    .map(|(i, (cid, _))| (cid.as_str(), i))
                    .collect();
                results.sort_by_key(|r| {
                    r["candidate_id"]
                        .as_str()
                        .and_then(|c| order.get(c))
                        .copied()
                        .unwrap_or(999)
                });
            }
        }

        if signals.fault && fetch_pages {
            // Ranking runs on titles and snippets, before any page is read.
            // Put the pages that state a fault first.
            results.sort_by_key(|r| !says_whats_wrong(r));
        }
        let verdict = assess(query, &results, fetch_pages);
        let elapsed_ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
        let mut payload = json!({
            "query": query,
            "elapsed_ms": elapsed_ms,
            "query_cache_hit": false,
            "results": results,
            "plan": {
                "language": disc.plan.language,
                "topics": disc.plan.topics,
                "sites": disc.plan.sites,
                "fallback": disc.plan.fallback,
                "open_web": disc.open_web_used,
                "sources_with_results": disc.sources_with_results,
                "learned": injected,
            },
            "fetch_stats": {
                "discovery_fetches": disc_fetches,
                "discovery_bytes": disc_bytes,
                "page_fetches": p_fetches,
                "page_bytes": p_bytes,
                "total_fetches": disc_fetches + p_fetches,
                "total_bytes": disc_bytes + p_bytes,
                "robots_skips": disc_rob + p_rob,
            }
        });
        merge(&mut payload, verdict);
        let has_err = results.iter().any(|r| r["status"].as_str() == Some("ERR"));
        if cacheable && !results.is_empty() && !has_err && !timed_out {
            let cache = self.cache.clone();
            let raw = payload.to_string();
            let _ = tokio::task::spawn_blocking(move || cache.set_query(&qh, &raw)).await;
        }
        if hints.is_empty()
            && let Some(ref l) = self.learn
        {
            let served: HashSet<String> = results
                .iter()
                .filter(|r| r["status"] == 200 || r["status"] == "not-fetched")
                .filter_map(|r| r["url"].as_str())
                .map(base_domain)
                .collect();
            let l = l.clone();
            let d = today();
            let _ = tokio::task::spawn_blocking(move || l.record_served(&served, d)).await;
        }
        payload
    }

    fn inject_learned(&self, cands: &mut Vec<Candidate>, learned: Vec<LearnedUrl>) -> usize {
        let known: HashSet<String> = cands.iter().filter_map(|c| sanitize_url(&c.url)).collect();
        let before = cands.len();
        for l in learned.into_iter().filter(|l| !known.contains(&l.url)) {
            cands.push(Candidate {
                source: site_for_url(&self.registry, &l.url)
                    .map_or_else(|| "learned".to_string(), |s| s.id.clone()),
                title: unslug(&l.url),
                snippet: l.product,
                published: None,
                method: "learned".into(),
                score: l.counts.usefulness(),
                body: String::new(),
                url: l.url,
            });
        }
        cands.len() - before
    }

    pub async fn fetch_one_page(&self, raw_url: &str) -> Value {
        self.fetch_page_clipped(raw_url, 8000).await
    }

    pub async fn fetch_page_clipped(&self, raw_url: &str, max_chars: usize) -> Value {
        let res = self.fetcher.get(raw_url, GetOpts::default()).await;
        if res.robots_skipped {
            return json!({
                "url": raw_url,
                "ok": false,
                "robots_allowed": false,
                "error": "robots.txt disallows this URL; not fetched",
            });
        }
        if !res.ok() {
            let reason = res
                .error
                .unwrap_or_else(|| format!("HTTP {}", res.status_tag));
            return json!({
                "url": raw_url,
                "ok": false,
                "robots_allowed": res.robots_allowed,
                "status": res.status,
                "error": reason,
            });
        }
        let html = res.text;
        let final_u = res.final_url.clone();
        let text = tokio::task::spawn_blocking(move || {
            extract_text(&html, Some(&final_u), SOFT_MIN_CHARS)
        })
        .await
        .unwrap_or_default();
        if text.trim().is_empty() {
            return json!({
                "url": raw_url,
                "ok": false,
                "robots_allowed": true,
                "status": res.status,
                "error": "no extractable main text",
            });
        }
        let chars = text.chars().count();
        let verdict = classify_fetch(res.status, &res.status_tag, chars, &text);
        if !res.from_cache
            && let Some(ref ts) = self.trust
        {
            let ts = ts.clone();
            let u = res.final_url.clone();
            let _ = tokio::task::spawn_blocking(move || ts.record_fetch_verdict(&u, verdict)).await;
        }
        let truncated = chars > max_chars;
        let clipped: String = text.chars().take(max_chars).collect();
        json!({
            "url": raw_url,
            "final_url": res.final_url,
            "ok": true,
            "robots_allowed": true,
            "status": res.status,
            "verdict": verdict,
            "cached": res.from_cache,
            "chars": chars,
            "truncated": truncated,
            "text": clipped,
        })
    }

    pub async fn health(&self, probe: bool) -> Value {
        let mut by_lang: HashMap<String, usize> = HashMap::new();
        for s in &self.registry.sites {
            *by_lang.entry(s.language.clone()).or_insert(0) += 1;
        }
        let idx_report = match self.index {
            Some(ref idx) => {
                let idx_c = idx.clone();
                let stats = tokio::task::spawn_blocking(move || idx_c.stats())
                    .await
                    .ok();
                let mut val = stats
                    .and_then(|s| serde_json::to_value(s).ok())
                    .unwrap_or(json!(null));
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("path".into(), json!(idx.path.display().to_string()));
                }
                val
            }
            None => json!({"missing": true, "pages": 0}),
        };
        let snap = self.breaker.snapshot();
        let mut circuit_open: Vec<String> = snap
            .iter()
            .filter(|(_, v)| v.open)
            .map(|(k, _)| k.clone())
            .collect();
        circuit_open.sort();

        let trust_stats = match self.trust {
            Some(ref t) => {
                let t = t.clone();
                tokio::task::spawn_blocking(move || t.stats())
                    .await
                    .unwrap_or(Value::Null)
            }
            None => json!(null),
        };

        let mut report = json!({
            "ok": true,
            "sites": self.registry.sites.len(),
            "skipped_sites": self.registry.skipped.iter().map(|s| &s.domain).collect::<Vec<_>>(),
            "by_language": by_lang,
            "tranco_domains": self.tranco.len(),
            "ranker": { "in_process": true },
            "sources_trust": trust_stats,
            "index": idx_report,
            "circuit_open": circuit_open,
            "circuit": snap,
            "fetcher": self.fetcher.stats.snapshot(),
            "storage_bytes": self.storage_bytes().into_iter().collect::<HashMap<_, _>>(),
            "uptime_s": self.started.elapsed().as_secs(),
        });

        if probe {
            let mut set = JoinSet::new();
            for site in self.registry.sites.clone() {
                let f = self.fetcher.clone();
                let sm = self.sitemap_mem.clone();
                let idx_opt = self.index.clone();
                set.spawn(async move {
                    let t0 = Instant::now();
                    let q = health_query_for(&site.id);
                    let site_has_index = match idx_opt {
                        Some(ref idx)
                            if site
                                .methods
                                .iter()
                                .any(|m| m.kind == "sitemap" || m.kind == "rss") =>
                        {
                            let idx_c = idx.clone();
                            let sid = site.id.clone();
                            tokio::task::spawn_blocking(move || idx_c.site_pages(&sid) > 0)
                                .await
                                .unwrap_or(false)
                        }
                        _ => false,
                    };
                    let (method, status, links) = if let Some(ref idx) = idx_opt
                        && site_has_index
                    {
                        let sid = site.id.clone();
                        let idx_c = idx.clone();
                        let cands = tokio::task::spawn_blocking(move || {
                            idx_c.query(&[sid], q, 20, &HashMap::new())
                        })
                        .await
                        .unwrap_or_default();
                        (
                            "index".to_string(),
                            if cands.is_empty() { "no-results" } else { "ok" }.to_string(),
                            cands.len(),
                        )
                    } else {
                        let outcomes = run_site(&site, q, &f, &sm).await;
                        let links: usize = outcomes.iter().map(|o| o.candidates.len()).sum();
                        let m = outcomes
                            .first()
                            .map(|o| o.method.clone())
                            .unwrap_or_else(|| "?".into());
                        let st = outcomes
                            .last()
                            .map(|o| o.status.clone())
                            .unwrap_or_else(|| "no-method".into());
                        (m, st, links)
                    };
                    json!({
                        "site": site.id,
                        "method": method,
                        "status": status,
                        "links": links,
                        "secs": (t0.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    })
                });
            }
            let mut probes = Vec::new();
            while let Some(res) = set.join_next().await {
                if let Ok(v) = res {
                    probes.push(v);
                }
            }
            probes.sort_by(|a, b| {
                a["site"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["site"].as_str().unwrap_or(""))
            });
            let all_ok = probes.iter().all(|p| p["links"].as_u64().unwrap_or(0) > 0);
            report["ok"] = json!(all_ok);
            report["probe"] = json!(probes);
        }
        report
    }
}

struct FetchedPage {
    status_num: Option<u16>,
    status_tag: String,
    html_bytes: usize,
    markdown: String,
    verdict: &'static str,
    from_cache: bool,
}

async fn fetch_many(
    fetcher: &Arc<Fetcher>,
    urls: &[String],
    budget_ms: u64,
) -> (HashMap<String, FetchedPage>, bool) {
    let mut set = JoinSet::new();
    for u in urls.iter().cloned() {
        let f = fetcher.clone();
        set.spawn(async move {
            let res = f
                .get(
                    &u,
                    GetOpts {
                        // A page that has not answered in 10 s will not improve the result.
                        // Three retries would hold every other result behind it.
                        // Discovery keeps the longer default because the fetch is its only source.
                        timeout_s: 10.0,
                        retries: 1,
                        ..GetOpts::default()
                    },
                )
                .await;
            if res.robots_skipped {
                return (
                    u,
                    FetchedPage {
                        status_num: None,
                        status_tag: "robots".into(),
                        html_bytes: 0,
                        markdown: String::new(),
                        verdict: "robots-denied",
                        from_cache: false,
                    },
                );
            }
            let md = if res.ok() {
                let html = res.text;
                let url_for_ext = u.clone();
                tokio::task::spawn_blocking(move || {
                    extract_text(&html, Some(&url_for_ext), SOFT_MIN_CHARS)
                })
                .await
                .unwrap_or_default()
            } else {
                String::new()
            };
            let verdict = classify_fetch(res.status, &res.status_tag, md.chars().count(), &md);
            (
                u,
                FetchedPage {
                    status_num: res.status,
                    status_tag: res.status_tag,
                    html_bytes: res.body.len(),
                    markdown: md,
                    verdict,
                    from_cache: res.from_cache,
                },
            )
        });
    }

    let mut out = HashMap::new();
    let mut timed_out = false;
    if budget_ms > 0 {
        let deadline = tokio::time::sleep(Duration::from_millis(budget_ms));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    timed_out = true;
                    set.abort_all();
                    break;
                }
                next = set.join_next() => {
                    match next {
                        Some(Ok((u, page))) => { out.insert(u, page); }
                        Some(Err(_)) => {}
                        None => break,
                    }
                }
            }
        }
    } else {
        while let Some(res) = set.join_next().await {
            if let Ok((u, page)) = res {
                out.insert(u, page);
            }
        }
    }
    (out, timed_out)
}

fn make_result(
    cand: &Candidate,
    score: f64,
    markdown: &str,
    status: Value,
    t0: Instant,
    cache_hit: bool,
    candidate_id: &str,
) -> Value {
    let ms = (t0.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
    json!({
        "url": cand.url,
        "domain": url_host(&cand.url),
        "title": cand.title,
        "snippet": cand.snippet,
        "published": cand.published,
        "source": cand.source,
        "method": cand.method,
        "rank_score": score,
        "clean_markdown": markdown,
        "status": status,
        "latency_ms": ms,
        "cache_hit": cache_hit,
        "candidate_id": candidate_id,
    })
}

fn merge(payload: &mut Value, extra: Value) {
    if let (Some(dst), Value::Object(src)) = (payload.as_object_mut(), extra) {
        dst.extend(src);
    }
}

fn url_host(raw: &str) -> String {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const OFFLINE_REGISTRY: &str = "version: 1
sites:
  - id: acme
    name: Acme
    domain: acme-widgets.com
    topics: [general]
    language: en
    methods:
      - type: url_pattern
        max_query_terms: 0
";

    #[tokio::test]
    async fn learned_urls_join_ranking_and_hints_stay_per_request() {
        let dir = std::env::temp_dir().join(format!("magnet-learnq-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("registry.yaml"), OFFLINE_REGISTRY).unwrap();
        let mut searcher = Searcher::open(SearchConfig {
            registry_path: dir.join("registry.yaml"),
            tranco_path: dir.join("missing_tranco.txt"),
            index_path: None,
            cache_path: dir.join("pipe.sqlite"),
            fetch_cache_path: dir.join("fetch.sqlite"),
            sources_path: dir.join("sources.sqlite"),
            learn_path: dir.join("learn.sqlite"),
            ..Default::default()
        })
        .unwrap();
        let learn_db = dir.join("learn.sqlite");
        let store = LearnStore::open(&learn_db, LearnConfig::default()).unwrap();
        let d = today().format("%Y-%m-%d").to_string();
        let line = |url: &str, n: u32| {
            json!({"product": "acme widget", "kind": "review", "lang": "en", "country": "",
                   "url": url, "signal": "useful", "count": n, "day": d})
            .to_string()
        };
        store
            .ingest(
                &[
                    line("https://www.acme-widgets.com/widget-review", 3),
                    line("https://acme-widgets.com/rare", 2),
                    line("https://other-widgets.com/acme-widget-teardown", 3),
                ]
                .join("\n"),
                today(),
            )
            .unwrap();
        searcher.learn = Some(Arc::new(store));

        let q = "acme widget review";
        let plain = searcher.search(q, 5, false, None, &Hints::default()).await;
        let score = |p: &Value, needle: &str| -> f64 {
            p["results"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["url"].as_str().unwrap().contains(needle))
                .map(|r| r["rank_score"].as_f64().unwrap())
                .unwrap_or_else(|| panic!("{needle} missing from {p}"))
        };
        assert_eq!(plain["plan"]["learned"], 2);
        assert!(plain["sufficient"].is_boolean() && plain["confidence"].is_number());
        assert!(!plain.to_string().contains("acme-widgets.com/rare"));
        assert_eq!(plain["results"][0]["source"], "acme");
        let ratio = score(&plain, "teardown") / score(&plain, "widget-review");

        let hints = Hints::new(
            &["other-widgets.com".into()],
            &["acme-widgets.com".into()],
            None,
        )
        .unwrap();
        let hinted = searcher.search(q, 5, false, None, &hints).await;
        let hinted_ratio = score(&hinted, "teardown") / score(&hinted, "widget-review");
        assert!(
            hinted_ratio > ratio * 1.6,
            "{ratio} -> {hinted_ratio}: avoid demotes, prefer boosts"
        );

        let off = LearnConfig {
            ranking: false,
            ..LearnConfig::default()
        };
        searcher.learn = Some(Arc::new(LearnStore::open(&learn_db, off).unwrap()));
        let unlearned = searcher.search(q, 5, false, None, &Hints::default()).await;
        assert_eq!(unlearned["plan"]["learned"], 0);
        assert!(unlearned["results"].as_array().unwrap().is_empty());

        let qh = query_key(&searcher.registry_fp, 5, q);
        let seeded = r#"{"results":[],"plan":{}}"#;
        searcher.cache.set_query(&qh, seeded);
        let with_hints = searcher.search(q, 5, true, None, &hints).await;
        assert_eq!(with_hints["query_cache_hit"], false);
        assert_eq!(searcher.cache.get_query(&qh).as_deref(), Some(seeded));
        let cached = searcher.search(q, 5, true, None, &Hints::default()).await;
        assert_eq!(cached["query_cache_hit"], true);

        let other_fp = sha16("other-registry");
        assert_ne!(query_key(&other_fp, 5, q), qh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pipeline_cache_roundtrip_and_clear() {
        let dir = std::env::temp_dir().join(format!("magnet-pipe-{}", rand::random::<u64>()));
        let cache = PipelineCache::open(&dir.join("pipe.sqlite")).unwrap();
        cache.set_query("q1", r#"{"ok":true}"#);
        assert_eq!(cache.get_query("q1").as_deref(), Some(r#"{"ok":true}"#));
        cache.set_content(
            "u1",
            "q1",
            "https://example.com/a",
            "example.com",
            "body",
            "200",
        );
        assert_eq!(
            cache.get_content("u1", "q1"),
            Some(("body".to_string(), "200".to_string()))
        );
        cache.clear_queries();
        assert!(cache.get_query("q1").is_none());
        assert!(cache.get_content("u1", "q1").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_expires_and_caps_fetch_and_pipeline_caches() {
        let dir = std::env::temp_dir().join(format!("magnet-prune-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let fetch_db = dir.join("fetch.sqlite");
        Connection::open(&fetch_db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE http_cache(url TEXT PRIMARY KEY, status INTEGER, headers TEXT, body BLOB, fetched_at REAL);",
            )
            .unwrap();
        let fetcher = Fetcher::open(&fetch_db).unwrap();
        let cache = PipelineCache::open(&dir.join("pipe.sqlite")).unwrap();
        let now = now_epoch();
        {
            let conn = Connection::open(&fetch_db).unwrap();
            for (i, age_h) in [0.0, 1.0, 2.0, 500.0].iter().enumerate() {
                conn.execute(
                    "INSERT INTO http_cache VALUES (?1, 200, '{}', ?2, ?3)",
                    params![
                        format!("https://e.test/{i}"),
                        vec![0u8; 1000],
                        now - age_h * 3600.0
                    ],
                )
                .unwrap();
            }
        }
        cache.set_query("fresh", "{}");
        cache.set_query("old", "{}");
        cache.set_content("u", "old", "https://e.test/x", "e.test", "md", "200");
        {
            let conn = cache.conn.lock().unwrap_or_else(PoisonError::into_inner);
            conn.execute(
                "UPDATE qcache SET cached_at = 0 WHERE query_hash = 'old'",
                [],
            )
            .unwrap();
            conn.execute("UPDATE cache SET fetched_at = 0", []).unwrap();
        }

        let cfg = PruneConfig {
            fetch_max_age_s: 168.0 * 3600.0,
            fetch_max_bytes: 2500,
            interval_mins: 0.0,
        };
        let report = prune_storage(&fetcher, &cache, None, &cfg, true);
        assert_eq!(report["fetch_cache"]["expired"], 1);
        assert_eq!(report["fetch_cache"]["evicted"], 1);
        assert_eq!(report["fetch_cache"]["stored_bytes"], 2004);
        assert_eq!(report["query_cache_expired"], 1);
        assert_eq!(report["content_cache_expired"], 1);
        assert!(cache.get_query("fresh").is_some());

        let conn = Connection::open(&fetch_db).unwrap();
        let mut stmt = conn
            .prepare("SELECT url FROM http_cache ORDER BY url")
            .unwrap();
        let left: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(left, vec!["https://e.test/0", "https://e.test/1"]);
        let mode: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "vacuum should switch legacy caches to incremental");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fetch_many_reports_timeout_when_budget_expires() {
        use crate::http::{RawResponse, Transport};
        use std::future::Future;
        use std::pin::Pin;

        struct SlowTransport;
        impl Transport for SlowTransport {
            fn get<'a>(
                &'a self,
                url: &'a str,
                _headers: &'a HashMap<String, String>,
                _timeout: Duration,
            ) -> Pin<Box<dyn Future<Output = Result<RawResponse, String>> + Send + 'a>>
            {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    Ok(RawResponse {
                        status: 200,
                        body: b"<html><body>slow</body></html>".to_vec(),
                        headers: HashMap::new(),
                        final_url: url.to_string(),
                    })
                })
            }
        }

        let dir = std::env::temp_dir().join(format!("magnet-timeout-{}", rand::random::<u64>()));
        let fetcher = Arc::new(
            Fetcher::with_transport(&dir.join("fetch.sqlite"), Box::new(SlowTransport), 2, 0.0)
                .unwrap(),
        );
        let (res, timed_out) =
            fetch_many(&fetcher, &["https://slow.example/page".into()], 30).await;
        assert!(res.is_empty());
        assert!(timed_out);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
