//! Hybrid BM25 + character trigram + path-scope matcher for L2 scoped memory
//! and historical ledger/vault retrieval. Handles Korean, English, and snake_case symbols.

use std::collections::{BTreeMap, BTreeSet};

use crate::hash::normalize_rel_path;
use crate::ledger::LedgerRecord;
use crate::vault::VaultRef;

fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub fn match_scope(record_scopes: &[String], query_paths: &[String]) -> bool {
    if query_paths.is_empty() {
        return false;
    }
    for rs_raw in record_scopes {
        let rs = normalize_rel_path(rs_raw).to_ascii_lowercase();
        if rs.is_empty() || rs == "*" {
            return true;
        }
        let rs_base = rs.rsplit('/').next().unwrap_or(&rs);
        for qp_raw in query_paths {
            let qp = normalize_rel_path(qp_raw).to_ascii_lowercase();
            if qp.is_empty() {
                continue;
            }
            let qp_base = qp.rsplit('/').next().unwrap_or(&qp);
            if rs == qp {
                return true;
            }
            if qp.starts_with(&format!("{}/", rs)) || rs.starts_with(&format!("{}/", qp)) {
                return true;
            }
            if rs.contains('*') || rs.contains('?') {
                if glob_match(&rs, &qp) || glob_match(&rs, qp_base) {
                    return true;
                }
            }
            if !rs.contains('/') && rs_base == qp_base {
                return true;
            }
        }
    }
    false
}

fn tokenize(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.' || ch == '/' {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            if cur.chars().count() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 2 {
        out.push(cur);
    }
    out
}

fn trigrams(s: &str) -> BTreeSet<String> {
    let chars: Vec<char> = s
        .chars()
        .flat_map(|c| c.to_lowercase())
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut out = BTreeSet::new();
    if chars.len() < 3 {
        if !chars.is_empty() {
            out.insert(chars.into_iter().collect());
        }
        return out;
    }
    for w in chars.windows(3) {
        out.insert(w.iter().collect());
    }
    out
}

pub fn bm25_score(query_terms: &[String], doc_text: &str, idf: &BTreeMap<String, f64>, avgdl: f64) -> f64 {
    if query_terms.is_empty() {
        return 0.0;
    }
    let toks = tokenize(doc_text);
    if toks.is_empty() {
        return 0.0;
    }
    let mut tf: BTreeMap<&str, usize> = BTreeMap::new();
    for t in &toks {
        *tf.entry(t.as_str()).or_insert(0) += 1;
    }
    let dl = toks.len() as f64;
    let k1 = 1.2;
    let b = 0.75;
    let mut score = 0.0;
    for qt in query_terms {
        if let Some(&f) = tf.get(qt.as_str()) {
            let f = f as f64;
            let w = idf.get(qt.as_str()).copied().unwrap_or(1.0);
            score += w * ((f * (k1 + 1.0)) / (f + k1 * (1.0 - b + b * (dl / avgdl.max(1.0)))));
        }
    }
    score
}

pub fn search_records<'a>(
    records: &'a [LedgerRecord],
    query: &str,
    paths: &[String],
    limit: usize,
) -> Vec<(f64, &'a LedgerRecord)> {
    if records.is_empty() {
        return Vec::new();
    }
    let q_terms = tokenize(query);
    let q_tri = trigrams(query);
    let docs: Vec<String> = records
        .iter()
        .map(|r| {
            format!(
                "{} {} {} {} {} {}",
                r.id,
                r.kind,
                r.scope_paths.join(" "),
                r.text,
                r.why,
                r.next_action
            )
        })
        .collect();

    let n = docs.len() as f64;
    let avgdl = docs.iter().map(|d| tokenize(d).len() as f64).sum::<f64>() / n.max(1.0);
    let mut idf: BTreeMap<String, f64> = BTreeMap::new();
    for qt in &q_terms {
        let df = docs
            .iter()
            .filter(|d| tokenize(d).iter().any(|t| t == qt))
            .count() as f64;
        idf.insert(qt.clone(), ((n - df + 0.5) / (df + 0.5) + 1.0).ln().max(0.1));
    }

    let mut scored: Vec<(f64, &'a LedgerRecord)> = Vec::new();
    for (rec, doc) in records.iter().zip(docs.iter()) {
        let scope_hit = match_scope(&rec.scope_paths, paths);
        let bm = bm25_score(&q_terms, doc, &idf, avgdl);
        let tri = if q_tri.is_empty() {
            0.0
        } else {
            let dt = trigrams(doc);
            let inter = q_tri.intersection(&dt).count() as f64;
            if inter > 0.0 {
                inter / q_tri.len() as f64
            } else {
                0.0
            }
        };
        let mut total = (if scope_hit { 4.0 } else { 0.0 }) + bm + tri * 2.0;
        if rec.kind == "dead_end" && (scope_hit || bm > 0.0 || tri > 0.25) {
            total += 1.5;
        }
        if total > 0.15 || (query.trim().is_empty() && paths.is_empty()) {
            scored.push((total, rec));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit.max(1));
    scored
}

pub fn search_vault_meta(metas: &[VaultRef], query: &str, limit: usize) -> Vec<(f64, VaultRef)> {
    let q_terms = tokenize(query);
    let q_tri = trigrams(query);
    if q_terms.is_empty() && q_tri.is_empty() {
        return metas.iter().take(limit).cloned().map(|m| (1.0, m)).collect();
    }
    let mut scored = Vec::new();
    for m in metas {
        let doc = format!("{} {} {}", m.id, m.source, m.headline);
        let dt = trigrams(&doc);
        let inter = q_tri.intersection(&dt).count() as f64;
        let tri = if q_tri.is_empty() { 0.0 } else { inter / q_tri.len() as f64 };
        let term_hits = q_terms
            .iter()
            .filter(|t| doc.to_ascii_lowercase().contains(t.as_str()))
            .count() as f64;
        let sc = term_hits * 1.5 + tri * 2.0;
        if sc > 0.2 {
            scored.push((sc, m.clone()));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit.max(1));
    scored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_matching_handles_prefixes_globs_and_windows_paths() {
        assert!(match_scope(&["src/server.rs".into()], &["src\\server.rs".into()]));
        assert!(match_scope(&["src/".into()], &["src/net/http.rs".into()]));
        assert!(match_scope(&["src/*.rs".into()], &["src/main.rs".into()]));
        assert!(match_scope(&["*".into()], &["anything/file.py".into()]));
        assert!(!match_scope(&["src/auth.rs".into()], &["src/ui.rs".into()]));
    }
}
