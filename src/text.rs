use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use regex::Regex;
use sha2::{Digest, Sha256};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "best", "by", "can", "do", "does", "for", "from",
    "how", "i", "in", "is", "it", "my", "of", "on", "or", "review", "reviews", "the", "to", "vs",
    "what", "when", "where", "which", "with", "test", "price", "fiyat", "nasil", "nedir", "mi",
    "mu", "bir", "ve", "ile", "icin", "en", "iyi", "hangi", "ne", "2023", "2024", "2025", "2026",
    "not", "after", "before",
];

const PRODUCT_GROUPS: &[&[&str]] = &[
    &["buzdolabi", "refrigerator", "fridge"],
    &["camasir", "washing", "washer"],
    &["bulasik", "dishwasher"],
    &["firin", "oven"],
    &["supurge", "vacuum"],
    &["kombi", "boiler"],
    &["araba", "arac", "car", "otomobil", "vehicle"],
    &["telefon", "phone", "smartphone"],
    &["televizyon", "tv"],
    &["kulaklik", "headphone", "headphones", "earbuds"],
    &["ekran", "screen", "display"],
    &["batarya", "battery"],
    &["klima", "air conditioner"],
    &["termosifon", "water heater"],
    &["recall", "recalled", "cagirma", "toplatma"],
    &["complaint", "complaints", "sikayet", "sorun"],
    &["review", "inceleme", "yorum"],
    &["price", "fiyat"],
    &["repair", "tamir", "onarim"],
    &["fault", "ariza", "hata", "error"],
    &["pressure", "basinc"],
    &["leak", "akitiyor", "akma"],
    &["drain", "tahliye", "bosaltma"],
    &["volkswagen", "vw"],
    &["chevrolet", "chevy"],
    &["shattered", "exploded", "explosion", "burst"],
    &["clicking", "creaking", "creak", "popping"],
];

/// Failures that a query names exactly. A page about another failure of the same product does not
/// answer it: brake pads for a car do not answer "rear window shattered".
const SYMPTOMS: &[&str] = &[
    "shattered",
    "exploded",
    "explosion",
    "burst",
    "cracked",
    "crackling",
    "stalled",
    "seized",
    "clicking",
    "creaking",
    "creak",
    "popping",
    "rattling",
    "squeaking",
    "misfire",
    "leaking",
    "overheating",
];

/// Words that mark a page as stating a fault. They are folded to ASCII.
/// A product hub, a price listing or a spec sheet carries none of them.
///
/// `problem`, `issue`, `error` and `fail` are absent on purpose. In academic and software text they
/// introduce questions and stack traces, not product faults. A paper titled "a problem about
/// infinite Galois extensions" passed as a fault report for a Bosch appliance.
pub const FAULT_STEMS: &[&str] = &[
    "fault",
    "faulty",
    "defect",
    "defekt",
    "defektli",
    "broken",
    "recall",
    "complaint",
    "leak",
    "overheat",
    "shatter",
    "explod",
    "crack",
    "stall",
    "seiz",
    "misfir",
    "warranty",
    "repair",
    "glitch",
    "crash",
    "malfunction",
    "failure",
    "reklamation",
    "panne",
    "probleme",
    "problema",
    "guasto",
    "difetto",
    "sorun",
    "sikayet",
    "ariza",
    "bozuk",
    "bozuldu",
    "calismiyor",
    "tamir",
    "garanti",
    "sizinti",
    "akitiyor",
    "isinmiyor",
    "durmuyor",
];

/// Words that mark the query as asking about a fault. Do not use them to judge a page:
/// a maths paper can say "problem".
pub const FAULT_INTENT_WORDS: &[&str] = &[
    "problem",
    "problems",
    "issue",
    "issues",
    "fault",
    "faults",
    "error",
    "errors",
    "recall",
    "recalls",
    "complaint",
    "complaints",
    "warranty",
    "garanti",
    "sorun",
    "sorunlar",
    "ariza",
    "arizalar",
    "sikayet",
    "sikayetler",
    "defect",
    "broken",
    "bozuk",
    "fix",
    "tamir",
    "kronik",
];

/// Phrases that mark the query as asking about a fault. They are folded like `FAULT_PHRASES`.
const FAULT_INTENT_PHRASES: &[&str] = &[
    "loses power",
    "lost power",
    "loss of power",
    "won t start",
    "won t restart",
    "does not start",
];

/// Failure statements that exist only as phrases. Folding turns an apostrophe into a space,
/// so `won't` is `won t` here.
pub const FAULT_PHRASES: &[&str] = &[
    "not working",
    "not work",
    "stopped working",
    "stops working",
    "does not work",
    "doesn t work",
    "won t turn on",
    "no longer works",
    "keeps stopping",
    "shuts off",
    "wears out",
    "gave out",
];

fn fault_stems() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| FAULT_STEMS.iter().copied().collect())
}

/// Word lists hold dictionary forms. A page says `defective`, `arizasi` or `calismiyor`,
/// with the stems `defect`, `ariza` and `calism`.
/// A token matches when its folded form or its stem is listed, or when its stem begins with a
/// listed word of five letters or more.
fn is_listed(token: &str, words: &HashSet<&str>) -> bool {
    let raw = fold(token);
    if words.contains(raw.as_str()) {
        return true;
    }
    let stem = stem_token(&raw);
    words.contains(stem.as_str())
        || words
            .iter()
            .any(|w| w.len() >= 5 && (stem.starts_with(w) || raw.starts_with(w)))
}

/// Match phrases on the folded text because they span tokens.
pub fn fault_signal(text: &str) -> bool {
    let stems = fault_stems();
    if tokenize(text).iter().any(|t| is_listed(t, stems)) {
        return true;
    }
    let collapsed = collapse(text);
    FAULT_PHRASES.iter().any(|p| collapsed.contains(p))
}

fn collapse(text: &str) -> String {
    let spaced: String = fold(text)
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a stem names one exact failure, such as `shatter`.
pub fn is_symptom(stem: &str) -> bool {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| SYMPTOMS.iter().map(|s| stem_token(s)).collect())
        .contains(stem)
}

pub fn fault_intent(query: &str) -> bool {
    let intent: HashSet<&str> = FAULT_INTENT_WORDS.iter().copied().collect();
    let stems = fault_stems();
    query_terms(query, true)
        .iter()
        .any(|t| is_listed(t, &intent) || is_listed(t, stems) || is_symptom(&stem_token(t)))
        || {
            let collapsed = collapse(query);
            FAULT_INTENT_PHRASES
                .iter()
                .chain(FAULT_PHRASES)
                .any(|p| collapsed.contains(p))
        }
}

fn stopwords() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| STOPWORDS.iter().copied().collect())
}

fn alias_map() -> &'static HashMap<String, Vec<String>> {
    static MAP: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut idx = HashMap::new();
        for group in PRODUCT_GROUPS {
            let mut aliases: Vec<String> = group.iter().map(|a| stem_token(a)).collect();
            aliases.sort();
            aliases.dedup();
            for &member in *group {
                idx.insert(member.to_string(), aliases.clone());
                idx.insert(stem_token(member), aliases.clone());
            }
        }
        idx
    })
}

pub fn fold(text: &str) -> String {
    let mapped: String = text
        .chars()
        .map(|c| match c {
            'ç' | 'Ç' => 'c',
            'ğ' | 'Ğ' => 'g',
            'ı' | 'İ' | 'î' => 'i',
            'ö' | 'Ö' => 'o',
            'ş' | 'Ş' => 's',
            'ü' | 'Ü' | 'û' => 'u',
            'â' => 'a',
            _ => c,
        })
        .collect();
    mapped
        .nfkd()
        .filter(|&c| !is_combining_mark(c))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

pub fn tokenize(text: &str) -> Vec<String> {
    let folded = fold(text);
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in folded.chars() {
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

pub fn is_model_token(token: &str) -> bool {
    let len = token.len();
    (2..=8).contains(&len)
        && token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && token.bytes().any(|b| b.is_ascii_lowercase())
        && token.bytes().any(|b| b.is_ascii_digit())
}

pub fn query_terms(query: &str, keep_stopwords: bool) -> Vec<String> {
    let raw = tokenize(query);
    let sw = stopwords();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in &raw {
        if token.len() < 2 && !token.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if !keep_stopwords && sw.contains(token.as_str()) {
            continue;
        }
        if seen.insert(token.clone()) {
            out.push(token.clone());
        }
    }
    for pair in raw.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let combined = format!("{a}{b}");
        if (3..=20).contains(&combined.len()) && a.len() <= 3 && b.len() <= 3 {
            if !keep_stopwords && (sw.contains(a.as_str()) || sw.contains(b.as_str())) {
                continue;
            }
            if seen.insert(combined.clone()) {
                out.push(combined);
            }
        }
    }
    for pair in raw.windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let a_alpha = a.bytes().all(|c| c.is_ascii_alphabetic());
        let a_digit = a.bytes().all(|c| c.is_ascii_digit());
        let b_alpha = b.bytes().all(|c| c.is_ascii_alphabetic());
        let b_digit = b.bytes().all(|c| c.is_ascii_digit());
        if (a_alpha && b_digit) || (a_digit && b_alpha) {
            let combined = format!("{a}{b}");
            if (3..=12).contains(&combined.len()) && seen.insert(combined.clone()) {
                out.push(combined);
            }
        }
    }
    out
}

pub fn slugify(text: &str) -> String {
    query_terms(text, true).join("-")
}

fn stem_once(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let len = chars.len();
    if len <= 3 || token.bytes().all(|b| b.is_ascii_digit()) {
        return token.to_string();
    }
    let slice = |n: usize| -> String { chars[..len - n].iter().collect() };
    if token.ends_with("leri") || token.ends_with("lari") || token.ends_with("ları") {
        return slice(4);
    }
    if (token.ends_with("miyor")
        || token.ends_with("mıyor")
        || token.ends_with("muyor")
        || token.ends_with("müyor"))
        && len > 6
    {
        return slice(5);
    }
    if (token.ends_with("uyor")
        || token.ends_with("üyor")
        || token.ends_with("ıyor")
        || token.ends_with("iyor"))
        && len > 6
    {
        return slice(4);
    }
    if (token.ends_with("maz") || token.ends_with("mez")) && len > 5 {
        return slice(3);
    }
    if (token.ends_with("er") || token.ends_with("ar")) && len >= 5 {
        return slice(2);
    }
    if token.ends_with("ment") && len > 6 {
        return slice(4);
    }
    if token.ends_with("ies") && len > 4 {
        return format!("{}y", slice(3));
    }
    if token.ends_with("ied") && len > 4 {
        return format!("{}y", slice(3));
    }
    if token.ends_with("ing") && len > 5 {
        return slice(3);
    }
    if token.ends_with("ed") && len > 4 {
        return slice(2);
    }
    if token.ends_with("es") && len > 4 {
        return slice(1);
    }
    if token.ends_with('s') && !token.ends_with("ss") && len > 3 {
        return slice(1);
    }
    if token.ends_with("si") && len > 5 {
        return slice(2);
    }
    if (token.ends_with("yu") || token.ends_with("yü")) && len > 4 {
        return slice(2);
    }
    if (token.ends_with("ma") || token.ends_with("me")) && len > 5 {
        return slice(2);
    }
    if let Some(&last) = chars.last()
        && matches!(last, 'i' | 'ı' | 'u' | 'ü')
        && len > 5
    {
        return slice(1);
    }
    token.to_string()
}

pub fn stem_token(token: &str) -> String {
    let mut tok = fold(token);
    for _ in 0..3 {
        let next = stem_once(&tok);
        if next == tok {
            break;
        }
        tok = next;
    }
    tok
}

pub fn match_tokens(text: &str) -> HashSet<String> {
    tokenize(text).into_iter().map(|t| stem_token(&t)).collect()
}

/// If one page writes a model name of the query as one word (`f150`), the pages that write it as two
/// words (`f-150`) get that word too. If no page does, nothing is added: `airpods pro 2` must not
/// turn into a model `pro2` that a page about AirPods Pro lacks.
pub fn share_model_names(terms: &[String], pages: &[String], tokens: &mut [HashSet<String>]) {
    let models: Vec<&String> = terms
        .iter()
        .filter(|t| is_model_token(t) && tokens.iter().any(|toks| toks.contains(*t)))
        .collect();
    if models.is_empty() {
        return;
    }
    for (toks, page) in tokens.iter_mut().zip(pages) {
        for pair in tokenize(page).windows(2) {
            let joined = pair.concat();
            if models.contains(&&joined) {
                toks.insert(joined);
            }
        }
    }
}

/// The `match_tokens` of each page, with shared model names.
pub fn match_tokens_all(query: &str, pages: &[String]) -> Vec<HashSet<String>> {
    let mut out: Vec<HashSet<String>> = pages.iter().map(|p| match_tokens(p)).collect();
    share_model_names(&query_terms(query, false), pages, &mut out);
    out
}

pub fn product_aliases(term: &str) -> Vec<String> {
    let map = alias_map();
    map.get(term)
        .cloned()
        .unwrap_or_else(|| vec![stem_token(term)])
}

pub fn ranker_text(text: &str) -> String {
    tokenize(text)
        .into_iter()
        .map(|t| stem_token(&t))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn ranker_query(text: &str) -> String {
    let terms = query_terms(text, false);
    let term_set: HashSet<&str> = terms.iter().map(|s| s.as_str()).collect();
    let mut extra = Vec::new();
    for term in &terms {
        for alias in product_aliases(term) {
            if !term_set.contains(alias.as_str()) && !extra.contains(&alias) {
                extra.push(alias);
            }
        }
    }
    extra.sort();
    ranker_text(&format!("{text} {}", extra.join(" ")))
}

pub fn unslug(url: &str) -> String {
    static EXT_RE: OnceLock<Regex> = OnceLock::new();
    static SEP_RE: OnceLock<Regex> = OnceLock::new();
    let ext_re =
        EXT_RE.get_or_init(|| Regex::new(r"(?i)\.([sx]?html?|php\d?|aspx?|jsp)$").unwrap());
    let sep_re = SEP_RE.get_or_init(|| Regex::new(r"[-_/]+").unwrap());

    let after_scheme = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let path = after_scheme.split_once('/').map(|x| x.1).unwrap_or("");
    let path = path.split(&['?', '#'][..]).next().unwrap_or("");
    let path = ext_re.replace(path, "");
    sep_re
        .replace_all(&path, " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn long_ago(days: i64) -> String {
    (Utc::now() - Duration::days(days)).to_rfc3339()
}

pub fn iso_date(value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(v) {
        return Some(dt.with_timezone(&Utc).to_rfc3339());
    }
    if let Ok(dt) = DateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S%z") {
        return Some(dt.with_timezone(&Utc).to_rfc3339());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).to_rfc3339());
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S") {
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).to_rfc3339());
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(v) {
        return Some(dt.with_timezone(&Utc).to_rfc3339());
    }
    let prefix: String = v.chars().take(10).collect();
    if let Ok(d) = NaiveDate::parse_from_str(&prefix, "%Y-%m-%d") {
        let dt = d.and_hms_opt(0, 0, 0)?;
        return Some(DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc).to_rfc3339());
    }
    None
}

pub fn sha16(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_compaction_and_turkish_stemming() {
        let terms = query_terms("samsung galaxy note 7 recall", false);
        assert!(terms.contains(&"note7".to_string()));
        assert_eq!(stem_token("filtresi"), "filtre");
        assert_eq!(stem_token("arizasi"), "ariza");
        assert_eq!(stem_token("recalled"), "recall");
        assert_eq!(stem_token("dishwashers"), "dishwash");
    }

    #[test]
    fn fold_and_unslug() {
        assert_eq!(fold("Bulaşık Makinesi Şikâyet"), "bulasik makinesi sikayet");
        assert_eq!(
            unslug("https://www.rtings.com/tv/reviews/lg/c1-oled.html?foo=1"),
            "tv reviews lg c1 oled"
        );
    }

    #[test]
    fn fault_intent_is_the_question_fault_signal_is_the_answer() {
        assert!(fault_intent("anker a1652 problems"));
        assert!(fault_intent("camasir makinesi sikayet"));
        assert!(!fault_intent("anker a1652 price"));
        assert!(!fault_intent("samsung galaxy s24 specs"));
        assert!(fault_intent("nissan rogue rear window shattered"));
        assert!(fault_intent("honda pilot steering wheel clicking noise"));
        assert!(fault_intent("honda engine won't restart"));
        assert!(!fault_intent("honda pilot towing capacity"));
        assert!(!fault_signal(
            "How to install the app: click here to download"
        ));

        assert!(fault_signal("The hinge broke and Dell refused the repair"));
        assert!(fault_signal("Cihaz acildiktan sonra calismiyor"));
        assert!(fault_signal(
            "Why is my tablet not working after the update?"
        ));
        // A paper that merely says "problem" is not a page about a faulty product.
        assert!(!fault_signal(
            "A problem about infinite Galois extensions of Q"
        ));
        assert!(!fault_signal(
            "Buy the Anker 621 MagGo power bank, price 49.99"
        ));
    }
}
