//! Version-exact docs search over Sphinx `searchindex.js`.
//! Every Sphinx build ships this static file. Fetching it lets Magnet search the docs for the pinned version without a search API.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Number, Value};

const MAX_JS_DEPTH: usize = 64;

/// Sphinx emits JS literals with bare keys, so `serde_json` cannot parse them.
pub fn parse_js_literal(src: &str) -> Option<Value> {
    let mut p = Js {
        b: src.as_bytes(),
        i: 0,
        depth: 0,
    };
    let v = p.value()?;
    Some(v)
}

struct Js<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl Js<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] as char).is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.b.get(self.i).copied()
    }
    fn value(&mut self) -> Option<Value> {
        if self.depth >= MAX_JS_DEPTH {
            return None;
        }
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' | b'\'' => self.string().map(Value::String),
            b't' if self.b[self.i..].starts_with(b"true") => {
                self.i += 4;
                Some(Value::Bool(true))
            }
            b'f' if self.b[self.i..].starts_with(b"false") => {
                self.i += 5;
                Some(Value::Bool(false))
            }
            b'n' if self.b[self.i..].starts_with(b"null") => {
                self.i += 4;
                Some(Value::Null)
            }
            _ => self.number(),
        }
    }
    fn object(&mut self) -> Option<Value> {
        self.i += 1;
        self.depth += 1;
        let res = (|| {
            let mut m = Map::new();
            loop {
                match self.peek()? {
                    b'}' => {
                        self.i += 1;
                        return Some(Value::Object(m));
                    }
                    b',' => self.i += 1,
                    b'"' | b'\'' => {
                        let k = self.string()?;
                        self.colon()?;
                        m.insert(k, self.value()?);
                    }
                    _ => {
                        let start = self.i;
                        while self.i < self.b.len() {
                            let c = self.b[self.i];
                            if c == b':' || (c as char).is_ascii_whitespace() {
                                break;
                            }
                            self.i += 1;
                        }
                        let k = std::str::from_utf8(&self.b[start..self.i])
                            .ok()?
                            .to_string();
                        if k.is_empty() {
                            return None;
                        }
                        self.colon()?;
                        m.insert(k, self.value()?);
                    }
                }
            }
        })();
        self.depth -= 1;
        res
    }
    fn colon(&mut self) -> Option<()> {
        (self.peek()? == b':').then(|| self.i += 1)
    }
    fn array(&mut self) -> Option<Value> {
        self.i += 1;
        self.depth += 1;
        let res = (|| {
            let mut out = Vec::new();
            loop {
                match self.peek()? {
                    b']' => {
                        self.i += 1;
                        return Some(Value::Array(out));
                    }
                    b',' => self.i += 1,
                    _ => out.push(self.value()?),
                }
            }
        })();
        self.depth -= 1;
        res
    }
    fn string(&mut self) -> Option<String> {
        let q = self.b[self.i];
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        while self.i < self.b.len() {
            let c = self.b[self.i];
            self.i += 1;
            if c == q {
                return String::from_utf8(out).ok();
            }
            if c != b'\\' {
                out.push(c);
                continue;
            }
            let e = *self.b.get(self.i)?;
            self.i += 1;
            match e {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'b' | b'f' => {}
                b'u' => {
                    let end = self.i.checked_add(4)?;
                    let hex = std::str::from_utf8(self.b.get(self.i..end)?).ok()?;
                    self.i = end;
                    let mut cp = u32::from_str_radix(hex, 16).ok()?;
                    if (0xD800..0xDC00).contains(&cp)
                        && self.b.get(self.i..).is_some_and(|r| r.starts_with(b"\\u"))
                        && let Some(lo_start) = self.i.checked_add(2)
                        && let Some(lo_end) = self.i.checked_add(6)
                        && let Some(lo_bytes) = self.b.get(lo_start..lo_end)
                        && let Ok(lo_str) = std::str::from_utf8(lo_bytes)
                        && let Ok(lo) = u32::from_str_radix(lo_str, 16)
                        && (0xDC00..=0xDFFF).contains(&lo)
                    {
                        self.i = lo_end;
                        cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                    }
                    let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                other => out.push(other),
            }
        }
        None
    }
    fn number(&mut self) -> Option<Value> {
        let start = self.i;
        while self.i < self.b.len()
            && matches!(
                self.b[self.i],
                b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9'
            )
        {
            self.i += 1;
        }
        let s = std::str::from_utf8(&self.b[start..self.i]).ok()?;
        if let Ok(n) = s.parse::<i64>() {
            return Some(Value::Number(n.into()));
        }
        Number::from_f64(s.parse::<f64>().ok()?).map(Value::Number)
    }
}

#[derive(Debug)]
pub struct Obj {
    pub full: String,
    pub doc: usize,
    pub anchor: String,
    pub kind: String,
}

#[derive(Debug)]
pub struct DocsIndex {
    pub root: String,
    pub docnames: Vec<String>,
    pub titles: Vec<String>,
    terms: HashMap<String, Vec<usize>>,
    titleterms: HashMap<String, Vec<usize>>,
    pub objects: Vec<Obj>,
    /// Distinct indexed terms per page. Sphinx stores which pages a term appears on, not how often,
    /// so this is the only length signal. Without it, large pages win every query.
    doclen: Vec<u32>,
    avg_len: f64,
}

fn doc_list(v: &Value) -> Vec<usize> {
    match v {
        Value::Number(n) => n.as_u64().map(|x| vec![x as usize]).unwrap_or_default(),
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_u64().map(|x| x as usize))
            .collect(),
        _ => Vec::new(),
    }
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .map(|x| x.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

impl DocsIndex {
    pub fn parse(js: &str, root: &str) -> Option<Self> {
        let start = js.find("setIndex(")? + "setIndex(".len();
        let v = parse_js_literal(&js[start..])?;
        let docnames = str_list(&v["docnames"]);
        if docnames.is_empty() {
            return None;
        }
        let titles = str_list(&v["titles"]);
        let n_docs = docnames.len();
        let map = |key: &str| -> HashMap<String, Vec<usize>> {
            v[key]
                .as_object()
                .map(|o| {
                    o.iter()
                        .map(|(k, d)| {
                            let docs = doc_list(d).into_iter().filter(|&id| id < n_docs).collect();
                            (k.to_lowercase(), docs)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let (terms, titleterms) = (map("terms"), map("titleterms"));

        let kind_of = |t: u64| -> String {
            v["objnames"][t.to_string()]
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(|x| x.as_str())
                .unwrap_or("object")
                .to_string()
        };
        let mut objects = Vec::new();
        if let Some(prefixes) = v["objects"].as_object() {
            for (prefix, entries) in prefixes {
                let mut push = |name: &str, arr: &[Value]| {
                    let full = if prefix.is_empty() {
                        name.to_string()
                    } else {
                        format!("{prefix}.{name}")
                    };
                    let doc = arr.first().and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    let kind = kind_of(arr.get(1).and_then(|x| x.as_u64()).unwrap_or(0));
                    let raw = arr.get(3).and_then(|x| x.as_str()).unwrap_or("");
                    let anchor = match raw {
                        "" => full.clone(),
                        "-" => format!("module-{full}"),
                        a => a.to_string(),
                    };
                    if doc < docnames.len() {
                        objects.push(Obj {
                            full,
                            doc,
                            anchor,
                            kind,
                        });
                    }
                };
                match entries {
                    // Sphinx 5 and later: [[doc, type, prio, anchor, name], ...]
                    Value::Array(list) => {
                        for e in list {
                            if let Some(a) = e.as_array() {
                                let name = a.get(4).and_then(|x| x.as_str()).unwrap_or("");
                                push(name, a);
                            }
                        }
                    }
                    // Older Sphinx: {name: [doc, type, prio, anchor]}
                    Value::Object(o) => {
                        for (name, e) in o {
                            if let Some(a) = e.as_array() {
                                push(name, a);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut doclen = vec![0u32; docnames.len()];
        for docs in terms.values().chain(titleterms.values()) {
            for &d in docs {
                if let Some(n) = doclen.get_mut(d) {
                    *n += 1;
                }
            }
        }
        let counted = doclen.iter().filter(|n| **n > 0).count().max(1);
        let avg_len = doclen.iter().map(|n| *n as f64).sum::<f64>() / counted as f64;
        Some(Self {
            root: root.to_string(),
            docnames,
            titles,
            terms,
            titleterms,
            objects,
            doclen,
            avg_len: if avg_len > 0.0 { avg_len } else { 1.0 },
        })
    }

    /// Sphinx stores Porter stems. Cut up to three letters from the query word to find the stem
    /// (`distances` -> `distanc`).
    fn stem_hits<'a>(map: &'a HashMap<String, Vec<usize>>, term: &str) -> Vec<&'a Vec<usize>> {
        if let Some(d) = map.get(term) {
            return vec![d];
        }
        let mut out = Vec::new();
        let chars: Vec<char> = term.chars().collect();
        for cut in 1..=3 {
            if chars.len() <= cut + 3 {
                break;
            }
            let stem: String = chars[..chars.len() - cut].iter().collect();
            if let Some(d) = map.get(&stem) {
                out.push(d);
                break;
            }
        }
        // Porter turns a final `y` into `i`: `apply` -> `appli`.
        if out.is_empty() && term.ends_with('y') {
            let alt = format!("{}i", &term[..term.len() - 1]);
            if let Some(d) = map.get(&alt) {
                out.push(d);
            }
        }
        out
    }

    pub fn search(&self, terms: &[String], dotted: &[String], k: usize, link: &str) -> Vec<DocHit> {
        let n = self.docnames.len() as f64;
        let mut doc_score: HashMap<usize, f64> = HashMap::new();
        let mut coverage: HashMap<usize, u32> = HashMap::new();
        for t in terms {
            for (map, w) in [(&self.terms, 1.0), (&self.titleterms, 2.5)] {
                for docs in Self::stem_hits(map, t) {
                    let idf = (1.0 + n / (1.0 + docs.len() as f64)).ln();
                    for &d in docs {
                        *doc_score.entry(d).or_default() += w * idf;
                        if w < 2.0 {
                            *coverage.entry(d).or_default() += 1;
                        }
                    }
                }
            }
        }
        let mut hits: Vec<DocHit> = Vec::new();
        for o in &self.objects {
            let lower = o.full.to_lowercase();
            let parts: Vec<&str> = lower.split('.').collect();
            let last = parts.last().copied().unwrap_or("");
            let words = name_words(o.full.rsplit('.').next().unwrap_or(""));
            let mut s = 0.0;
            let folded = fold_name(&lower);
            for d in dotted {
                let dn = fold_name(d);
                if lower == *d {
                    s += 34.0;
                } else if folded == dn {
                    s += 28.0;
                } else if folded.ends_with(&format!(".{dn}")) {
                    s += 14.0;
                } else if dn.ends_with(&format!(".{}", fold_name(last))) && last.len() > 2 {
                    s += 12.0;
                }
            }
            let mut matched = 0u32;
            for t in terms {
                if t.len() < 3 {
                    continue;
                }
                // Weight a name match by the rarity of the word. Every page mentions "value", so an object
                // named `value` does not answer a question about it. Without this weight, `numpy.char.join`
                // beat `numpy.stack` for "join a sequence of arrays".
                let word_weight = (self.idf_of(t) / 3.0).min(1.0);
                if last == t {
                    s += 6.0 * word_weight;
                    matched += 1;
                } else if words.iter().any(|w| w == t) {
                    s += 3.0 * word_weight;
                    matched += 1;
                } else if t.len() >= 4 && last.contains(t.as_str()) {
                    s += 1.5 * word_weight;
                } else if parts.iter().any(|p| p == t) {
                    s += 0.8 * word_weight;
                } else if words.iter().any(|w| is_abbreviation(w, t)) {
                    // Docs abbreviate in names and spell out in prose: `hist`/`histogram`, `eig`/`eigenvalues`.
                    s += 4.0 * word_weight;
                    matched += 1;
                }
            }
            if matched > 1 {
                // Covering more query words counts more than matching one word harder.
                s *= 1.0 + 0.5 * (matched - 1) as f64;
            }
            if s > 0.0 {
                // Prefer shallow names: `numpy.prod` before `numpy.ma.MaskedArray.prod`.
                s += 1.5 / parts.len() as f64;
                // The page score breaks ties between objects with the same name.
                // A name-only match is a guess about intent.
                s += 0.5 * doc_score.get(&o.doc).copied().unwrap_or(0.0);
                hits.push(DocHit {
                    url: format!("{}#{}", self.page_url(o.doc, link), o.anchor),
                    title: o.full.clone(),
                    snippet: format!("{} `{}` in {}", o.kind, o.full, self.title(o.doc)),
                    score: s,
                });
            }
        }
        let wanted: Vec<String> = dotted.iter().map(|d| fold_name(d)).collect();
        for (&d, &s) in &doc_score {
            let Some(docname) = self.docnames.get(d) else {
                continue;
            };
            let cov = coverage.get(&d).copied().unwrap_or(0) as f64;
            let mut score = (s * 0.5 + 0.8 * cov) * self.len_norm(d);
            let base = fold_name(
                docname
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(".html"),
            );
            let own = !wanted.is_empty()
                && wanted
                    .iter()
                    .any(|w| *w == base || base.ends_with(&format!(".{w}")));
            if own {
                // The page generated for the symbol, for example `reference/generated/numpy.convolve`.
                score += 20.0;
            } else if is_changelog(docname) {
                // Release notes name every symbol of the version. They match a task description better
                // than the reference page, but they answer "what changed". Demote them for every query.
                score *= 0.2;
            } else if is_story_page(docname) {
                // Galleries, tutorials and user guides have many words and one symbol each.
                // They win on term overlap but lose on answer.
                score *= 0.6;
            }
            hits.push(DocHit {
                url: self.page_url(d, link),
                title: self.title(d),
                snippet: format!("{} ({})", self.title(d), docname),
                score,
            });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut seen_pages = HashMap::new();
        let mut out = Vec::new();
        for h in hits {
            // Allow two hits per page. One huge page then cannot crowd out the rest.
            let page = h.url.split('#').next().unwrap_or("").to_string();
            let c = seen_pages.entry(page).or_insert(0);
            if *c >= 2 {
                continue;
            }
            *c += 1;
            out.push(h);
            if out.len() >= k {
                break;
            }
        }
        out
    }

    fn idf_of(&self, term: &str) -> f64 {
        let n = self.docnames.len() as f64;
        Self::stem_hits(&self.terms, term)
            .first()
            .map(|docs| (1.0 + n / (1.0 + docs.len() as f64)).ln())
            .unwrap_or(0.0)
    }

    /// BM25 length normalisation with tf held at 1. Release notes and API hubs are huge and mention every
    /// symbol of the version. Without this, they match every query a little and the right page not at all.
    fn len_norm(&self, d: usize) -> f64 {
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let len = self.doclen.get(d).copied().unwrap_or(0) as f64;
        let norm = 1.0 - B + B * (len / self.avg_len);
        let out = (K1 + 1.0) / (1.0 + K1 * norm);
        out.clamp(0.05, 3.0)
    }

    fn title(&self, d: usize) -> String {
        self.titles
            .get(d)
            .cloned()
            .or_else(|| self.docnames.get(d).cloned())
            .unwrap_or_default()
    }

    fn page_url(&self, d: usize, link: &str) -> String {
        let docname = self.docnames.get(d).map(String::as_str).unwrap_or("");
        link.replace("{root}", &self.root)
            .replace("{docname}", docname)
    }
}

/// Remove the leading underscores from each name component. Sphinx lists a public name and its private
/// twin (`_naive_greedy_...`). The private twin must not win by sort order.
fn fold_name(name: &str) -> String {
    name.split('.')
        .map(|part| part.trim_start_matches('_'))
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase()
}

fn is_changelog(docname: &str) -> bool {
    let p = docname.to_lowercase();
    ["release", "whatsnew", "changelog", "changes", "news"]
        .iter()
        .any(|t| p.contains(t))
}

fn is_story_page(docname: &str) -> bool {
    let p = docname.to_lowercase();
    [
        "gallery",
        "auto_examples",
        "examples",
        "tutorial",
        "user_guide",
        "howto",
        "explanation",
        "guide",
    ]
    .iter()
    .any(|t| p.contains(t))
}

fn is_abbreviation(word: &str, term: &str) -> bool {
    if word.len() < 3 || term.len() < 4 || word == term {
        return false;
    }
    term.starts_with(word) || word.starts_with(term)
}

fn name_words(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    for chunk in name.split(|c: char| c == '_' || !c.is_alphanumeric()) {
        let cs: Vec<char> = chunk.chars().collect();
        let mut cur = String::new();
        for (i, &c) in cs.iter().enumerate() {
            let next_lower = cs.get(i + 1).is_some_and(|n| n.is_lowercase());
            let prev_lower = i > 0 && (cs[i - 1].is_lowercase() || cs[i - 1].is_ascii_digit());
            if c.is_uppercase() && !cur.is_empty() && (prev_lower || next_lower) {
                out.push(cur.to_lowercase());
                cur.clear();
            }
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur.to_lowercase());
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct DocHit {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, PartialEq)]
pub struct DocsQuery {
    pub version: Option<String>,
    pub terms: Vec<String>,
    pub dotted: Vec<String>,
}

const DOC_STOP: &[&str] = &[
    "a",
    "an",
    "the",
    "of",
    "in",
    "on",
    "to",
    "for",
    "and",
    "or",
    "with",
    "by",
    "is",
    "are",
    "how",
    "what",
    "use",
    "using",
    "from",
    "into",
    "that",
    "this",
    "it",
    "be",
    "as",
    "at",
    "do",
    "does",
    "version",
    "python",
    "function",
    "method",
    "api",
    "docs",
    "documentation",
    "example",
    "code",
];

pub fn parse_query(query: &str, names: &[String]) -> DocsQuery {
    let mut version = None;
    let mut terms = Vec::new();
    let mut dotted = Vec::new();
    let is_name = |s: &str| names.iter().any(|n| n.eq_ignore_ascii_case(s));
    for raw in query.split_whitespace() {
        let tok =
            raw.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '='));
        if let Some((lib, ver)) = tok.split_once("==") {
            if is_name(lib) && looks_like_version(ver) {
                version = Some(ver.to_string());
            }
            continue;
        }
        if looks_like_version(tok) {
            if version.is_none() {
                version = Some(tok.to_string());
            }
            continue;
        }
        let low = tok.trim_end_matches(['(', ')', '.']).to_lowercase();
        if low.is_empty() || is_name(&low) {
            continue;
        }
        if low.contains('.') {
            let mut d = low.trim_start_matches('.').to_string();
            // Replace an alias prefix with the import name (`np.prod` -> `numpy.prod`).
            // The import name is the first package name without a dash.
            if let (Some((head, rest)), Some(import)) =
                (d.split_once('.'), names.iter().find(|n| !n.contains('-')))
                && is_name(head)
                && head != import
            {
                d = format!("{import}.{rest}");
            }
            dotted.push(d);
            for part in low.split('.') {
                if part.len() >= 3 && !is_name(part) {
                    terms.push(part.to_string());
                }
            }
            continue;
        }
        for part in low.split(|c: char| !c.is_alphanumeric() && c != '_') {
            if part.len() >= 2 && !DOC_STOP.contains(&part) {
                terms.push(part.to_string());
                if part.contains('_') {
                    terms.extend(part.split('_').filter(|p| p.len() >= 3).map(str::to_string));
                }
            }
        }
        // Treat a hyphen inside a name as part of one word: `p-values` is `combine_pvalues`.
        // Split into `p` and `values`, it hijacked the query because every API page says "values".
        let joined = low.replace('-', "");
        if low.contains('-') && joined.len() >= 4 && !DOC_STOP.contains(&joined.as_str()) {
            terms.push(joined);
        }
    }
    terms.dedup();
    DocsQuery {
        version,
        terms,
        dotted,
    }
}

fn looks_like_version(s: &str) -> bool {
    let mut parts = s.split('.');
    let first_ok = parts
        .next()
        .is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    first_ok
        && s.contains('.')
        && s.split('.')
            .skip(1)
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// A template without a placeholder is the fallback for a query that pins no version.
pub fn roots(templates: &[String], version: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for t in templates {
        let needs = t.contains("{version}") || t.contains("{minor}") || t.contains("{major}");
        match (needs, version) {
            (false, _) => out.push(t.clone()),
            (true, Some(v)) => {
                let nums: Vec<&str> = v.split('.').collect();
                let minor = nums.iter().take(2).copied().collect::<Vec<_>>().join(".");
                out.push(
                    t.replace("{version}", v)
                        .replace("{minor}", &minor)
                        .replace("{major}", nums[0]),
                );
            }
            (true, None) => {}
        }
    }
    out.dedup();
    out
}

const CACHE_CAP: usize = 12;

type Cache = Mutex<(HashMap<String, Arc<DocsIndex>>, Vec<String>)>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(|| Mutex::new((HashMap::new(), Vec::new())))
}

pub fn cached(root: &str) -> Option<Arc<DocsIndex>> {
    let g = cache().lock().ok()?;
    g.0.get(root).cloned()
}

pub fn remember(idx: DocsIndex) -> Arc<DocsIndex> {
    let arc = Arc::new(idx);
    if let Ok(mut g) = cache().lock() {
        let (map, order) = &mut *g;
        if !map.contains_key(&arc.root) {
            order.push(arc.root.clone());
        }
        map.insert(arc.root.clone(), arc.clone());
        while order.len() > CACHE_CAP {
            let old = order.remove(0);
            map.remove(&old);
        }
    }
    arc
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = r#"Search.setIndex({docnames:["index","reference/generated/scipy.spatial.distance.minkowski","reference/spatial.distance"],envversion:{"sphinx":56},filenames:["index.rst","a.rst","b.rst"],objects:{"scipy.spatial.distance":{minkowski:[1,1,1,""],cdist:[2,1,1,""]},"":{"scipy.spatial":[2,0,0,"-"]}},objnames:{"0":["py","module","Python module"],"1":["py","function","Python function"]},objtypes:{"0":"py:module","1":"py:function"},terms:{minkowski:[1,2],distanc:[1,2],weight:1,"été":0},titles:["Home","scipy.spatial.distance.minkowski","Distance computations"],titleterms:{minkowski:1,distanc:2}})"#;

    const NEW: &str = r#"Search.setIndex({"alltitles":{},"docnames":["index","generated/librosa.pyin"],"envversion":{"sphinx":61},"filenames":["index.rst","x.rst"],"objects":{"":[[0,0,0,"-","librosa"]],"librosa":[[1,1,1,"","pyin"]]},"objnames":{"0":["py","module","Python module"],"1":["py","function","Python function"]},"objtypes":{},"terms":{"pitch":1,"fundament":1,"frequenc":[0,1]},"titles":["Home","librosa.pyin"],"titleterms":{"pyin":1}})"#;

    #[test]
    fn parses_old_and_new_sphinx_formats() {
        let a = DocsIndex::parse(OLD, "https://docs.scipy.org/doc/scipy-1.9.2/").unwrap();
        assert_eq!(a.docnames.len(), 3);
        assert_eq!(a.objects.len(), 3);
        assert!(a.terms.contains_key("été"));
        let m = a
            .objects
            .iter()
            .find(|o| o.full == "scipy.spatial.distance.minkowski")
            .unwrap();
        assert_eq!(m.anchor, "scipy.spatial.distance.minkowski");
        assert_eq!(m.kind, "function");
        let module = a
            .objects
            .iter()
            .find(|o| o.full == "scipy.spatial")
            .unwrap();
        assert_eq!(module.anchor, "module-scipy.spatial");

        let b = DocsIndex::parse(NEW, "https://librosa.org/doc/latest/").unwrap();
        assert_eq!(b.objects.len(), 2);
        assert!(b.objects.iter().any(|o| o.full == "librosa.pyin"));
    }

    #[test]
    fn search_ranks_api_objects_and_stems() {
        let a = DocsIndex::parse(OLD, "https://docs.scipy.org/doc/scipy-1.9.2/").unwrap();
        let q = parse_query(
            "scipy==1.9.2 weighted minkowski distances",
            &["scipy".into()],
        );
        assert_eq!(q.version.as_deref(), Some("1.9.2"));
        let hits = a.search(&q.terms, &q.dotted, 5, "{root}{docname}.html");
        assert_eq!(
            hits[0].url,
            "https://docs.scipy.org/doc/scipy-1.9.2/reference/generated/scipy.spatial.distance.minkowski.html#scipy.spatial.distance.minkowski"
        );
        let b = DocsIndex::parse(NEW, "https://librosa.org/doc/latest/").unwrap();
        let q = parse_query(
            "librosa estimate fundamental frequency pyin",
            &["librosa".into()],
        );
        assert_eq!(
            b.search(&q.terms, &q.dotted, 3, "{root}{docname}.html")[0].title,
            "librosa.pyin"
        );
    }

    #[test]
    fn aliases_map_to_package_root_and_shallow_names_win() {
        let js = r#"Search.setIndex({docnames:["a","b","c"],objects:{"numpy":{prod:[0,1,1,""]},"numpy.ma.MaskedArray":{prod:[1,2,1,""]},"numpy.matrix":{prod:[2,2,1,""]}},objnames:{"1":["py","function","Python function"],"2":["py","method","Python method"]},terms:{prod:[0,1,2]},titles:["numpy.prod","ma","matrix"],titleterms:{}})"#;
        let idx = DocsIndex::parse(js, "https://numpy.org/doc/1.21/").unwrap();
        let names = vec!["numpy".to_string(), "np".to_string()];
        let q = parse_query("numpy==1.21.0 np.prod", &names);
        assert_eq!(q.dotted, vec!["numpy.prod"]);
        assert_eq!(
            idx.search(&q.terms, &q.dotted, 3, "{root}{docname}.html")[0].title,
            "numpy.prod"
        );
        let q = parse_query("numpy==1.21.0 product of array prod", &names);
        assert_eq!(
            idx.search(&q.terms, &q.dotted, 3, "{root}{docname}.html")[0].title,
            "numpy.prod"
        );
    }

    #[test]
    fn api_names_split_into_words() {
        assert_eq!(name_words("JSONHandler"), vec!["json", "handler"]);
        assert_eq!(name_words("send_file"), vec!["send", "file"]);
        assert_eq!(name_words("getLogger"), vec!["get", "logger"]);
        assert_eq!(name_words("FastICA"), vec!["fast", "ica"]);
    }

    #[test]
    fn query_parsing_and_roots() {
        let names = vec!["scikit-learn".to_string(), "sklearn".to_string()];
        let q = parse_query("sklearn 1.1 sklearn.decomposition.FastICA whiten", &names);
        assert_eq!(q.version.as_deref(), Some("1.1"));
        assert_eq!(q.dotted, vec!["sklearn.decomposition.fastica"]);
        assert!(
            q.terms.contains(&"fastica".to_string()) && q.terms.contains(&"whiten".to_string())
        );
        let tpl = vec![
            "https://flask.palletsprojects.com/en/{minor}.x/".to_string(),
            "https://flask.palletsprojects.com/en/stable/".to_string(),
        ];
        assert_eq!(
            roots(&tpl, Some("3.0.0")),
            vec![
                "https://flask.palletsprojects.com/en/3.0.x/",
                "https://flask.palletsprojects.com/en/stable/"
            ]
        );
        assert_eq!(
            roots(&tpl, None),
            vec!["https://flask.palletsprojects.com/en/stable/"]
        );
        assert!(
            !looks_like_version("abc") && looks_like_version("2.0.0") && looks_like_version("1.13")
        );
    }

    #[test]
    fn bounds_checks_oob_doc_ids() {
        let js = r#"Search.setIndex({docnames:["only"],objects:{},objnames:{},terms:{alpha:[0,999]},titles:["Only"],titleterms:{beta:50}})"#;
        let idx = DocsIndex::parse(js, "https://example.test/").unwrap();
        assert_eq!(idx.terms.get("alpha").unwrap(), &vec![0]);
        assert!(idx.titleterms.get("beta").unwrap().is_empty());
        let hits = idx.search(
            &["alpha".into(), "beta".into()],
            &[],
            5,
            "{root}{docname}.html",
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "Only");
        assert_eq!(idx.title(999), "");
        assert_eq!(
            idx.page_url(999, "{root}{docname}.html"),
            "https://example.test/.html"
        );
    }

    #[test]
    fn handles_bad_and_valid_surrogate_pairs_without_underflow() {
        let v = parse_js_literal(r#"{"bad":"\uD800\u0041","ok":"\uD83D\uDE00","tail":"\uD800"}"#)
            .unwrap();
        assert_eq!(v["bad"].as_str(), Some("\u{FFFD}A"));
        assert_eq!(v["ok"].as_str(), Some("😀"));
        assert_eq!(v["tail"].as_str(), Some("\u{FFFD}"));
    }

    #[test]
    fn caps_js_nesting_depth() {
        let shallow = format!("{}{}", "[".repeat(10), "]".repeat(10));
        assert!(parse_js_literal(&shallow).is_some());
        let deep = format!(
            "{}{}",
            "[".repeat(MAX_JS_DEPTH + 5),
            "]".repeat(MAX_JS_DEPTH + 5)
        );
        assert!(parse_js_literal(&deep).is_none());
        let deep_obj = format!(
            "{}{}",
            "{\"a\":".repeat(MAX_JS_DEPTH + 5),
            "}".repeat(MAX_JS_DEPTH + 5)
        );
        assert!(parse_js_literal(&deep_obj).is_none());
    }
}
