use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::text::{fault_intent, fault_signal, query_terms, stem_token};

const K1: f64 = 1.2;
const B: f64 = 0.75;
const PRIOR_LN: f64 = 13.815510557964274; // ln(1_000_000)
const TAU_DAYS: f64 = 90.0;
const ALPHA: f64 = 0.55;
const BETA: f64 = 0.45;
const GAMMA: f64 = 0.15;
const DELTA: f64 = 0.70;
/// A page that names every identity term is the product asked about; one that
/// names none of them is about something else, whatever its words say.
const IDENTITY_HIT: f64 = 0.60;
const IDENTITY_MISS: f64 = 0.50;
/// A fault page is the answer to "what goes wrong"; a hub page is not. The swing
/// here is deliberately as large as the discovery prior, so being the seller's own
/// catalogue page does not outrank a page that states the fault.
const FAULT_HIT: f64 = 0.45;
const FAULT_MISS: f64 = 0.30;

/// What the query asks for beyond its words: the exact product it names, and
/// whether it asks what goes wrong rather than what the thing is.
#[derive(Clone, Debug, Default)]
pub struct QuerySignals {
    pub identity: Vec<String>,
    pub fault: bool,
}

impl QuerySignals {
    pub fn from_query(query: &str) -> Self {
        let generic = crate::discover::generic_set();
        let mut identity: Vec<String> = Vec::new();
        for token in query_terms(query, false) {
            if generic.contains(token.as_str()) {
                continue;
            }
            let stem = stem_token(&token);
            if !identity.contains(&stem) {
                identity.push(stem);
            }
        }
        Self {
            identity,
            fault: fault_intent(query),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RankInput {
    pub id: String,
    pub domain: String,
    pub title: String,
    pub snippet: String,
    pub published: String,
    pub discovery: f64,
}

#[derive(Clone, Debug)]
pub struct RankedDoc {
    pub id: String,
    pub score: f64,
}

fn tokenize_ascii(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_epoch(s: &str, fallback: f64) -> f64 {
    DateTime::parse_from_rfc3339(s)
        .map(|d| {
            let utc = d.with_timezone(&Utc);
            utc.timestamp() as f64 + utc.timestamp_subsec_micros() as f64 / 1e6
        })
        .unwrap_or(fallback)
}

pub fn rank_docs(
    query_text: &str,
    docs: &[RankInput],
    domain_rank: &HashMap<String, u32>,
    now_epoch: f64,
    signals: &QuerySignals,
) -> Vec<RankedDoc> {
    if docs.is_empty() {
        return Vec::new();
    }
    let mut ql = tokenize_ascii(query_text);
    ql.sort();
    ql.dedup();
    if ql.is_empty() {
        return docs
            .iter()
            .map(|d| RankedDoc {
                id: d.id.clone(),
                score: 0.0,
            })
            .collect();
    }

    let n = docs.len();
    let mut doc_tokens = Vec::with_capacity(n);
    let mut df: HashMap<String, u32> = HashMap::new();
    let mut total_len = 0usize;

    for doc in docs {
        let toks = tokenize_ascii(&format!("{} {}", doc.title, doc.snippet));
        total_len += toks.len();
        let mut seen: Vec<&str> = Vec::with_capacity(toks.len().min(64));
        for t in &toks {
            if !seen.contains(&t.as_str()) {
                seen.push(t.as_str());
            }
        }
        for t in seen {
            *df.entry(t.to_string()).or_insert(0) += 1;
        }
        doc_tokens.push(toks);
    }
    let avgdl = (total_len as f64 / n as f64).max(1e-9);

    let qidx: HashMap<&str, usize> = ql
        .iter()
        .enumerate()
        .map(|(i, t)| (t.as_str(), i))
        .collect();
    let mut freq = vec![0u32; ql.len()];
    let mut bm = vec![0.0f64; n];
    let mut max_bm = 0.0f64;

    for (i, toks) in doc_tokens.iter().enumerate() {
        freq.fill(0);
        // Floor effective length at 0.65 * avgdl so short metadata-only stubs without snippets do not dominate rich abstracts.
        let dl = (toks.len() as f64).max(avgdl * 0.65);
        let mut matched = false;
        for t in toks {
            if let Some(&j) = qidx.get(t.as_str()) {
                freq[j] += 1;
                matched = true;
            }
        }
        if !matched {
            continue;
        }
        let mut bm25 = 0.0;
        for (j, &f) in freq.iter().enumerate() {
            if f == 0 {
                continue;
            }
            let df_t = df.get(&ql[j]).copied().unwrap_or(0) as f64;
            let idf = (1.0 + (n as f64 - df_t + 0.5) / (df_t + 0.5)).ln();
            let denom = f as f64 + K1 * (1.0 - B + B * dl / avgdl);
            bm25 += idf * (f as f64 * (K1 + 1.0)) / denom;
        }
        bm[i] = bm25;
        if bm25 > max_bm {
            max_bm = bm25;
        }
    }
    if max_bm <= 0.0 {
        max_bm = 1.0;
    }

    let mut ranked: Vec<(usize, f64)> = Vec::with_capacity(n);
    for (i, doc) in docs.iter().enumerate() {
        if bm[i] <= 0.0 {
            ranked.push((i, 0.0));
            continue;
        }
        let prior = match domain_rank.get(&doc.domain) {
            Some(&r) => (1_000_000f64 / (r as f64).max(1.0)).ln(),
            None => 0.0,
        };
        let pub_epoch = parse_epoch(&doc.published, now_epoch);
        let days = ((now_epoch - pub_epoch) / 86400.0).max(0.0);
        let fresh = (-days / TAU_DAYS).exp();
        let bm_s = bm[i] / max_bm;
        let prior_s = prior / PRIOR_LN;
        let mut sc = ALPHA * bm_s + BETA * prior_s + GAMMA * fresh + DELTA * doc.discovery;
        if !signals.identity.is_empty() {
            let named = signals
                .identity
                .iter()
                .filter(|t| doc_tokens[i].iter().any(|d| stem_token(d) == **t))
                .count();
            sc += if named == signals.identity.len() {
                IDENTITY_HIT
            } else if named == 0 {
                -IDENTITY_MISS
            } else {
                IDENTITY_HIT * (named as f64 / signals.identity.len() as f64)
            };
        }
        if signals.fault {
            sc += if fault_signal(&format!("{} {}", doc.title, doc.snippet)) {
                FAULT_HIT
            } else {
                -FAULT_MISS
            };
        }
        ranked.push((i, sc));
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .map(|(i, score)| RankedDoc {
            id: docs[i].id.clone(),
            score,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_lexical_and_authority_match_first() {
        let mut tranco = HashMap::new();
        tranco.insert("rtings.com".to_string(), 1500);
        let docs = vec![
            RankInput {
                id: "a".into(),
                domain: "rtings.com".into(),
                title: "lg c1 oled review".into(),
                snippet: "burn in test".into(),
                published: "2026-11-01T00:00:00Z".into(),
                discovery: 0.8,
            },
            RankInput {
                id: "b".into(),
                domain: "example.com".into(),
                title: "random tv news".into(),
                snippet: "oled panels".into(),
                published: "2026-11-01T00:00:00Z".into(),
                discovery: 0.1,
            },
            RankInput {
                id: "c".into(),
                domain: "rtings.com".into(),
                title: "headphones guide".into(),
                snippet: "wireless audio".into(),
                published: "2026-11-01T00:00:00Z".into(),
                discovery: 0.9,
            },
        ];
        let ranked = rank_docs(
            "lg c1 burn in",
            &docs,
            &tranco,
            1794000000.0,
            &QuerySignals::from_query("lg c1 burn in"),
        );
        assert_eq!(ranked[0].id, "a");
        assert!(ranked[0].score > ranked[1].score);
        assert_eq!(ranked[2].id, "c");
        assert_eq!(ranked[2].score, 0.0);
    }

    fn doc(id: &str, domain: &str, title: &str, snippet: &str, discovery: f64) -> RankInput {
        RankInput {
            id: id.into(),
            domain: domain.into(),
            title: title.into(),
            snippet: snippet.into(),
            published: "2026-11-01T00:00:00Z".into(),
            discovery,
        }
    }

    #[test]
    fn the_exact_model_outranks_a_famous_namesake() {
        let docs = vec![
            doc(
                "namesake",
                "de.wikipedia.org",
                "Albert Anker",
                "Albert Anker war ein Schweizer Maler und Zeichner",
                0.9,
            ),
            doc(
                "product",
                "www.anker.com",
                "Anker 621 MagGo battery a1652",
                "Power bank",
                0.2,
            ),
        ];
        let ranked = rank_docs(
            "anker a1652 problems",
            &docs,
            &HashMap::new(),
            1794000000.0,
            &QuerySignals::from_query("anker a1652 problems"),
        );
        assert_eq!(
            ranked[0].id, "product",
            "a page naming the model must beat a more authoritative page that does not"
        );
    }

    #[test]
    fn a_fault_page_outranks_a_product_hub() {
        let docs = vec![
            doc(
                "hub",
                "www.anker.com",
                "Anker 621 MagGo power bank a1652",
                "Buy now, price and specs",
                0.9,
            ),
            doc(
                "fault",
                "forum.test",
                "Anker 621 a1652 gets hot and stops charging",
                "Owners report the battery overheating",
                0.1,
            ),
        ];
        let ranked = rank_docs(
            "anker a1652 problems",
            &docs,
            &HashMap::new(),
            1794000000.0,
            &QuerySignals::from_query("anker a1652 problems"),
        );
        assert_eq!(ranked[0].id, "fault");
        assert!(QuerySignals::from_query("anker a1652 problems").fault);
        assert!(!QuerySignals::from_query("anker a1652 price").fault);
    }
}
