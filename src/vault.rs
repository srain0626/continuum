//! Content-addressable Evidence Vault under `.continuum/vault/`.
//! Stores verbatim tool outputs/logs keyed by SHA-256 prefix (12 hex chars) and emits
//! compact 1-line stub pointers so old bulky outputs can be evicted without losing detail.

use std::fs;
use std::path::{Path, PathBuf};

use crate::hash::sha256_12;
use crate::json::{self, atomic_write, iso_now, jnum, jobj, jstr, redact_secrets, truncate_chars, Val};

#[derive(Clone, Debug)]
pub struct VaultRef {
    pub id: String,
    pub source: String,
    pub bytes: usize,
    pub lines: usize,
    pub exit_code: Option<i32>,
    pub headline: String,
    pub created_at: String,
}

impl VaultRef {
    pub fn stub_line(&self) -> String {
        let ex = self
            .exit_code
            .map(|c| format!(" | exit={}", c))
            .unwrap_or_default();
        format!(
            "[ev:{} | {}{} | {}L/{}B | head: {} — recall with ctm_recall(ev_id=\"{}\")]",
            self.id,
            self.source,
            ex,
            self.lines,
            self.bytes,
            self.headline,
            self.id
        )
    }

    pub fn to_json(&self) -> Val {
        jobj(vec![
            ("id", jstr(&self.id)),
            ("source", jstr(&self.source)),
            ("bytes", jnum(self.bytes as f64)),
            ("lines", jnum(self.lines as f64)),
            (
                "exit_code",
                self.exit_code.map(|c| jnum(c as f64)).unwrap_or(Val::Null),
            ),
            ("headline", jstr(&self.headline)),
            ("created_at", jstr(&self.created_at)),
            ("stub", jstr(self.stub_line())),
        ])
    }

    pub fn from_json(v: &Val) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            source: v.get("source").and_then(|x| x.as_str()).unwrap_or("tool").to_string(),
            bytes: v.get("bytes").and_then(|x| x.as_usize()).unwrap_or(0),
            lines: v.get("lines").and_then(|x| x.as_usize()).unwrap_or(0),
            exit_code: v.get("exit_code").and_then(|x| x.as_i64()).map(|n| n as i32),
            headline: v.get("headline").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            created_at: v.get("created_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    }
}

pub fn sanitize_ev_id(id: &str) -> String {
    let s = id.trim();
    let s = s.strip_prefix("ev:").unwrap_or(s);
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect()
}

pub fn extract_headline(content: &str) -> String {
    let priority_needles = [
        "error[", "error:", "ERROR", "Error:", "FAIL", "FAILED",
        "panicked at", "Traceback", "Exception", "fatal:", "warning:",
    ];
    for needle in priority_needles {
        for ln in content.lines() {
            let t = ln.trim();
            if !t.is_empty() && t.contains(needle) {
                return truncate_chars(&redact_secrets(t).replace('\t', " "), 100);
            }
        }
    }
    for ln in content.lines() {
        let t = ln.trim();
        if !t.is_empty() {
            return truncate_chars(&redact_secrets(t).replace('\t', " "), 100);
        }
    }
    "(empty)".to_string()
}

pub fn parse_line_range(spec: &str) -> Option<(usize, usize)> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    let (a, b) = if let Some(pair) = s.split_once("..") {
        pair
    } else if let Some(pair) = s.split_once('-') {
        pair
    } else {
        let n = s.parse::<usize>().ok()?;
        return Some((n.max(1), n.max(1)));
    };
    let start = a.trim().parse::<usize>().ok().unwrap_or(1).max(1);
    let end = b.trim().parse::<usize>().ok().unwrap_or(start + 50).max(start);
    Some((start, end))
}

#[derive(Clone, Debug)]
pub struct VaultStore {
    pub dir: PathBuf,
}

impl VaultStore {
    pub fn new(state_dir: &Path) -> Self {
        Self { dir: state_dir.join("vault") }
    }

    pub fn put(
        &self,
        source_label: &str,
        content: &str,
        exit_code: Option<i32>,
    ) -> Result<VaultRef, String> {
        fs::create_dir_all(&self.dir).map_err(|e| format!("mkdir vault: {}", e))?;
        let id = sha256_12(content.as_bytes());
        let txt_path = self.dir.join(format!("{}.txt", id));
        let meta_path = self.dir.join(format!("{}.meta.json", id));
        if !txt_path.exists() {
            atomic_write(&txt_path, content)?;
        }
        let vref = VaultRef {
            id: id.clone(),
            source: truncate_chars(&source_label.replace('\n', " "), 40),
            bytes: content.len(),
            lines: content.lines().count().max(usize::from(!content.is_empty())),
            exit_code,
            headline: extract_headline(content),
            created_at: iso_now(),
        };
        if !meta_path.exists() {
            atomic_write(&meta_path, &vref.to_json().to_json_pretty())?;
        } else if let Ok(raw) = fs::read_to_string(&meta_path) {
            if let Ok(v) = json::parse(&raw) {
                if let Some(existing) = VaultRef::from_json(&v) {
                    return Ok(existing);
                }
            }
        }
        Ok(vref)
    }

    #[allow(dead_code)]
    pub fn read_meta(&self, id: &str) -> Option<VaultRef> {
        let sid = sanitize_ev_id(id);
        let raw = fs::read_to_string(self.dir.join(format!("{}.meta.json", sid))).ok()?;
        let v = json::parse(&raw).ok()?;
        VaultRef::from_json(&v)
    }

    pub fn list_meta(&self) -> Vec<VaultRef> {
        let Ok(entries) = fs::read_dir(&self.dir) else { return Vec::new() };
        let mut out = Vec::new();
        for ent in entries.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(raw) = fs::read_to_string(&p) {
                    if let Ok(v) = json::parse(&raw) {
                        if let Some(m) = VaultRef::from_json(&v) {
                            out.push(m);
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn recall(
        &self,
        id: &str,
        line_range: Option<(usize, usize)>,
        pattern: Option<&str>,
        max_chars: usize,
    ) -> Result<String, String> {
        let sid = sanitize_ev_id(id);
        if sid.is_empty() {
            return Err("invalid empty ev_id".to_string());
        }
        let txt_path = self.dir.join(format!("{}.txt", sid));
        let raw = fs::read_to_string(&txt_path)
            .map_err(|_| format!("evidence '{}' not found in vault", sid))?;
        let lines: Vec<&str> = raw.lines().collect();
        let total = lines.len();
        let cap = max_chars.max(200);

        let mut out = format!("[ev:{} | total={} lines | {} bytes]\n", sid, total, raw.len());

        if let Some(pat) = pattern.map(str::trim).filter(|p| !p.is_empty()) {
            let needle = pat.to_ascii_lowercase();
            let mut keep = vec![false; total];
            let mut hit_count = 0usize;
            for (i, ln) in lines.iter().enumerate() {
                if ln.to_ascii_lowercase().contains(&needle) {
                    hit_count += 1;
                    let lo = i.saturating_sub(2);
                    let hi = (i + 2).min(total.saturating_sub(1));
                    for k in lo..=hi {
                        keep[k] = true;
                    }
                }
            }
            if hit_count == 0 {
                out.push_str(&format!("(no lines matching '{}')", pat));
                return Ok(out);
            }
            let mut prev_kept = None::<usize>;
            let mut omitted = 0usize;
            for (i, ln) in lines.iter().enumerate() {
                if !keep[i] {
                    continue;
                }
                if let Some(prev) = prev_kept {
                    if i > prev + 1 {
                        out.push_str("...\n");
                    }
                }
                let entry = format!("{:>5}: {}\n", i + 1, ln);
                if out.len() + entry.len() > cap {
                    omitted += 1;
                    continue;
                }
                out.push_str(&entry);
                prev_kept = Some(i);
            }
            if omitted > 0 {
                out.push_str(&format!(
                    "... ({} matching lines omitted due to {}B cap; narrow with lines= or stricter pattern)",
                    omitted, cap
                ));
            }
            return Ok(out);
        }

        let (start_1, end_1) = line_range.unwrap_or((1, total.max(1)));
        let start = start_1.max(1).saturating_sub(1).min(total);
        let end = end_1.min(total);
        let mut last_shown = start;
        for i in start..end {
            let entry = format!("{:>5}: {}\n", i + 1, lines[i]);
            if out.len() + entry.len() > cap && i > start {
                out.push_str(&format!(
                    "... (truncated at line {}; continue with ctm_recall(ev_id=\"{}\", lines=\"{}..{}\"))",
                    i,
                    sid,
                    i + 1,
                    end.min(i + 120)
                ));
                return Ok(out);
            }
            out.push_str(&entry);
            last_shown = i + 1;
        }
        if last_shown < total && line_range.is_some() {
            out.push_str(&format!("(showing {}..{} of {} lines)", start + 1, last_shown, total));
        }
        Ok(out)
    }
}
