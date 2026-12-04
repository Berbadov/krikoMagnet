//! Version-exact API documentation search over Sphinx `searchindex.js`.
//!
//! Most Python libraries publish Sphinx docs per release, and every Sphinx
//! build ships a static `searchindex.js`: page names, titles, a stemmed term
//! index and the API object inventory (`module.Class.method` -> page#anchor).
//! Fetching that one file (politely, through the normal fetcher and its cache)
//! lets Magnet search the docs *for the exact version a query pins*
//! (`scipy==1.9.2 weighted minkowski distance`) without any search API.
//!
//! Registry sites opt in with `library:` and a `sphinx_index` method whose
//! `urls` are doc-root templates tried in order (`{version}`, `{minor}`,
//! `{major}` placeholders; a template without placeholders is the
//! version-agnostic fallback). `url_template` may override the page link form
//! (default `{root}{docname}.html`; dirhtml builds use `{root}{docname}/`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Number, Value};

// ------------------------------------------------------------------ JS parse

/// Parse a JS object/array literal as emitted by Sphinx (bare or quoted keys).
pub fn parse_js_literal(src: &str) -> Option<Value> {
    let mut p = Js {
        b: src.as_bytes(),
        i: 0,
    };
    let v = p.value()?;
    Some(v)
}

struct Js<'a> {
    b: &'a [u8],
    i: usize,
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
    }
    fn colon(&mut self) -> Option<()> {
        (self.peek()? == b':').then(|| self.i += 1)
    }
    fn array(&mut self) -> Option<Value> {
        self.i += 1;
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
                    let hex = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
                    self.i += 4;
                    let mut cp = u32::from_str_radix(hex, 16).ok()?;
                    if (0xD800..0xDC00).contains(&cp) && self.b[self.i..].starts_with(b"\\u") {
                        let lo = std::str::from_utf8(self.b.get(self.i + 2..self.i + 6)?).ok()?;
                        let lo = u32::from_str_radix(lo, 16).ok()?;
                        self.i += 6;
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

// --------------------------------------------------------------- the index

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
    /// Distinct indexed terms per page, the only length signal a Sphinx index carries: it stores
    /// which pages a term appears on, not how often. Pages without it win every query by bulk.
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
    /// Parse the body of a `searchindex.js` (`Search.setIndex({...})`).
    pub fn parse(js: &str, root: &str) -> Option<Self> {
        let start = js.find("setIndex(")? + "setIndex(".len();
        let v = parse_js_literal(&js[start..])?;
        let docnames = str_list(&v["docnames"]);
        if docnames.is_empty() {
            return None;
        }
        let titles = str_list(&v["titles"]);
        let map = |key: &str| -> HashMap<String, Vec<usize>> {
            v[key]
                .as_object()
                .map(|o| {
                    o.iter()
                        .map(|(k, d)| (k.to_lowercase(), doc_list(d)))
                        .collect()
                })
                .unwrap_or_default()
        };
        let (terms, titleterms) = (map("terms"), map("titleterms"));

        // objnames: {"0": ["py", "module", "Python module"], ...}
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
                    // Sphinx >= 5: [[doc, type, prio, anchor, name], ...]
                    Value::Array(list) => {
                        for e in list {
                            if let Some(a) = e.as_array() {
                                let name = a.get(4).and_then(|x| x.as_str()).unwrap_or("");
                                push(name, a);
                            }
                        }
                    }
                    // older: {name: [doc, type, prio, anchor]}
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

    /// Docs matching a query term: exact Sphinx (Porter) stems, or stems that
    /// are a short prefix of the query word ("distances" -> "distanc").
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
        // Porter: y -> i ("frequency" -> "frequenc", "apply" -> "appli")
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
                            // how many of the query's words this page carries at all
                            *coverage.entry(d).or_default() += 1;
                        }
                    }
                }
            }
        }
        let mut hits: Vec<DocHit> = Vec::new();
        // API objects: name parts against query words and dotted names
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
                    s += 34.0; // the name exactly as asked
                } else if folded == dn {
                    s += 28.0; // the same name, modulo a private underscore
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
                // How rare the word is here says how much a name match means: every page of a
                // library mentions "value" and "points", so an object named for one is not the
                // answer to a question about one. Without this, `numpy.char.join` beat
                // `numpy.stack` for "join a sequence of arrays".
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
                    // docs abbreviate in names and spell out in prose: hist/histogram,
                    // eig/eigenvalues, interp/interpolate, quad/quadrature
                    s += 4.0 * word_weight;
                    matched += 1;
                }
            }
            if matched > 1 {
                // covering more of the question is worth more than matching one word harder
                s *= 1.0 + 0.5 * (matched - 1) as f64;
            }
            if s > 0.0 {
                // canonical, shallow names first: `numpy.prod` before `numpy.ma.MaskedArray.prod`
                s += 1.5 / parts.len() as f64;
                // The page says what the object is for, and breaks ties between same-name
                // objects; a name-only match is a guess about intent.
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
            let cov = coverage.get(&d).copied().unwrap_or(0) as f64;
            let mut score = (s * 0.5 + 0.8 * cov) * self.len_norm(d);
            let docname = &self.docnames[d];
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
                // the page generated for the symbol itself, e.g. reference/generated/numpy.convolve
                score += 20.0;
            } else if is_changelog(docname) {
                // Release notes name every symbol of the version, so they match a task description
                // harder than the reference page that answers it, and answer "when did this
                // change" instead of "how do I do this". They crowded the top of natural-language
                // queries until they were demoted whether or not the query named a symbol.
                score *= 0.2;
            } else if is_story_page(docname) {
                // Galleries, tutorials and user guides are written per story: many words, one
                // symbol each. They beat the reference entry on term overlap and lose on answer.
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
            // at most two hits per page so one huge page cannot crowd out the rest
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

    /// idf of a query word in this index: a term every page mentions carries no evidence.
    fn idf_of(&self, term: &str) -> f64 {
        let n = self.docnames.len() as f64;
        Self::stem_hits(&self.terms, term)
            .first()
            .map(|docs| (1.0 + n / (1.0 + docs.len() as f64)).ln())
            .unwrap_or(0.0)
    }

    /// BM25 saturation with tf held at 1: a page twice as long scores half as much for the same
    /// term overlap. Release notes and API hubs are huge and mention every symbol of the version,
    /// so without this they answer every query a little and the right page not at all.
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
            .unwrap_or_else(|| self.docnames[d].clone())
    }

    fn page_url(&self, d: usize, link: &str) -> String {
        link.replace("{root}", &self.root)
            .replace("{docname}", &self.docnames[d])
    }
}

/// An API name with leading underscores folded away, component by component: Sphinx lists both
/// `naive_greedy_modularity_communities` and its private `_naive_greedy_...` twin, and a query for
/// the public one should not win on the private one because it happens to sort first.
fn fold_name(name: &str) -> String {
    name.split('.')
        .map(|part| part.trim_start_matches('_'))
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase()
}

/// Pages that answer "what changed" rather than "what is this API".
fn is_changelog(docname: &str) -> bool {
    let p = docname.to_lowercase();
    ["release", "whatsnew", "changelog", "changes", "news"]
        .iter()
        .any(|t| p.contains(t))
}

/// Pages written as a narrative rather than as one symbol's reference entry.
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

/// Whether a name word and a query word are the same word abbreviated, in either direction:
/// `hist`/`histogram`, `eig`/`eigenvalues`, `interp`/`interpolate`, `quad`/`quadrature`.
fn is_abbreviation(word: &str, term: &str) -> bool {
    if word.len() < 3 || term.len() < 4 || word == term {
        return false;
    }
    term.starts_with(word) || word.starts_with(term)
}

/// Lower-cased words of an API name: `JSONHandler` -> [json, handler],
/// `send_file` -> [send, file], `getLogger` -> [get, logger].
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

// ------------------------------------------------------------ query parsing

/// What a docs query asks for: an optional pinned version, plain search
/// words, and dotted API names (`scipy.spatial.distance.minkowski`).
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
            // alias prefix -> import name: `np.prod` -> `numpy.prod`, `sklearn.x` stays.
            // The import name is the first package name without a dash (scikit-learn -> sklearn).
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
                // snake_case words also match their pieces in the term index
                if part.contains('_') {
                    terms.extend(part.split('_').filter(|p| p.len() >= 3).map(str::to_string));
                }
            }
        }
        // A hyphen inside a name is one word, not two: "p-values" is `combine_pvalues`, and split
        // into "p" and "values" it hijacked the query, because every API page says "values".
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

/// Doc-root templates for a version, in registry order. Templates with
/// placeholders need a version; plain templates are the fallback.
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

// ------------------------------------------------------------- index cache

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
}
