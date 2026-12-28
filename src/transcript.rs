//! WAL transcript archiver, non-destructive Vault tool-output pruner,
//! and KV-prefix-safe JIT tail scope alert injector.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use crate::compiler::compile_packet;
use crate::hash::normalize_rel_path;
use crate::index::match_scope;
use crate::json::{self, atomic_write, jnum, jobj, jstr, truncate_chars, Val};
use crate::ledger::{check_staleness, ContinuumStore};

fn extract_messages_array(root: &Val) -> Option<Vec<Val>> {
    if let Some(arr) = root.as_arr() {
        return Some(arr.to_vec());
    }
    if let Some(arr) = root.get("messages").and_then(|v| v.as_arr()) {
        return Some(arr.to_vec());
    }
    None
}

fn msg_text(m: &Val) -> String {
    if let Some(s) = m.get("content").and_then(|v| v.as_str()) {
        return s.to_string();
    }
    if let Some(parts) = m.get("content").and_then(|v| v.as_arr()) {
        let mut out = String::new();
        for p in parts {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        return out;
    }
    if let Some(parts) = m.get("parts").and_then(|v| v.as_arr()) {
        let mut out = String::new();
        for p in parts {
            if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
            if let Some(st) = p.get("state") {
                if let Some(t) = st.get("output").and_then(|v| v.as_str()) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
        }
        return out;
    }
    String::new()
}

fn is_tool_role(m: &Val) -> bool {
    matches!(
        m.get("role").and_then(|v| v.as_str()),
        Some("tool" | "function")
    )
}

fn looks_like_rel_path(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '<' | '>'));
    if t.len() < 3 || t.len() > 140 || t.contains("://") {
        return false;
    }
    let has_slash = t.contains('/') || t.contains('\\');
    let has_ext = t
        .rsplit_once('.')
        .map(|(_, ext)| !ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or(false);
    (has_slash && has_ext) || (has_ext && !t.starts_with('.') && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
}

fn extract_paths_from_text(s: &str, out: &mut BTreeSet<String>) {
    for tok in s.split_whitespace() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>'));
        if looks_like_rel_path(cleaned) {
            out.insert(normalize_rel_path(cleaned));
        }
    }
}

fn extract_paths_from_messages(msgs: &[Val]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for m in msgs {
        extract_paths_from_text(&msg_text(m), &mut set);
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_arr()) {
            for tc in tcs {
                if let Some(arg_s) = tc.get("function").and_then(|f| f.get("arguments")).and_then(|v| v.as_str()) {
                    if let Ok(av) = json::parse(arg_s) {
                        for k in ["path", "file", "filePath", "file_path", "target"] {
                            if let Some(p) = av.get(k).and_then(|v| v.as_str()) {
                                set.insert(normalize_rel_path(p));
                            }
                        }
                    } else {
                        extract_paths_from_text(arg_s, &mut set);
                    }
                }
            }
        }
        if let Some(parts) = m.get("parts").and_then(|v| v.as_arr()) {
            for p in parts {
                if let Some(inp) = p.get("state").and_then(|s| s.get("input")) {
                    for k in ["path", "file", "filePath", "file_path", "target"] {
                        if let Some(pv) = inp.get(k).and_then(|v| v.as_str()) {
                            set.insert(normalize_rel_path(pv));
                        }
                    }
                }
            }
        }
    }
    set.into_iter().take(24).collect()
}

fn build_tool_name_map(msgs: &[Val]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for m in msgs {
        if let Some(tcs) = m.get("tool_calls").and_then(|v| v.as_arr()) {
            for tc in tcs {
                if let (Some(id), Some(name)) = (
                    tc.get("id").and_then(|v| v.as_str()),
                    tc.get("function").and_then(|f| f.get("name")).and_then(|v| v.as_str()),
                ) {
                    map.insert(id.to_string(), name.to_string());
                }
            }
        }
    }
    map
}

pub fn build_tail_scope_alert(store: &ContinuumStore, recent_msgs: &[Val]) -> Option<String> {
    let paths = extract_paths_from_messages(recent_msgs);
    if paths.is_empty() {
        return None;
    }
    let active = store.load_active_records();
    let mut lines = Vec::new();
    let mut already_seen = String::new();
    for m in recent_msgs {
        already_seen.push_str(&msg_text(m));
    }
    for r in active.iter() {
        if !matches!(r.kind.as_str(), "dead_end" | "decision" | "fact") {
            continue;
        }
        if !match_scope(&r.scope_paths, &paths) {
            continue;
        }
        if already_seen.contains(&r.id) {
            continue;
        }
        let stale = check_staleness(&store.workspace, r).tag();
        let icon = match r.kind.as_str() {
            "dead_end" => "WARN",
            "decision" => "ADR",
            _ => "FACT",
        };
        lines.push(format!(
            "[{} {}] {}{}",
            icon,
            r.id,
            truncate_chars(&r.text, 120),
            stale
        ));
        if lines.len() >= 4 {
            break;
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(format!(
            "\n---[Continuum Scope Alert: {}]---\n{}",
            truncate_chars(&paths.join(", "), 80),
            lines.join("\n")
        ))
    }
}

/// Replace bulky tool outputs older than `keep_recent` with lossless Vault stubs (`[ev:<id>...]`)
/// and optionally append a KV-prefix-safe JIT scope alert to the latest tool message.
pub fn prune_messages_json(
    store: &ContinuumStore,
    raw_json: &str,
    keep_recent_override: Option<usize>,
    inject_alert: bool,
) -> Result<Val, String> {
    store.ensure_initialized()?;
    let cfg = store.load_config();
    let root = json::parse(raw_json)?;
    let keep_recent = keep_recent_override
        .or_else(|| root.get("keep_recent").and_then(|v| v.as_usize()))
        .unwrap_or(cfg.keep_recent_tools);
    let min_chars = cfg.mask_tool_min_chars;
    let mut msgs = extract_messages_array(&root)
        .ok_or_else(|| "expected JSON array or {\"messages\": [...]}".to_string())?;
    let id_to_name = build_tool_name_map(&msgs);

    let tool_indices: Vec<usize> = msgs
        .iter()
        .enumerate()
        .filter(|(_, m)| is_tool_role(m))
        .map(|(i, _)| i)
        .collect();

    let mut vaulted_count = 0usize;
    let mut saved_chars = 0usize;

    if tool_indices.len() > keep_recent {
        let cutoff = tool_indices.len() - keep_recent;
        for &idx in &tool_indices[..cutoff] {
            let cid = msgs[idx]
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let tname = id_to_name.get(cid).map(|s| s.as_str()).unwrap_or("tool");
            // Never evict Continuum memory tool results so pointers stay inline.
            if tname.starts_with("ctm_") {
                continue;
            }
            let content = msg_text(&msgs[idx]);
            if content.len() < min_chars || content.starts_with("[ev:") {
                continue;
            }
            let vref = store.vault.put(tname, &content, None)?;
            let stub = vref.stub_line();
            saved_chars += content.len().saturating_sub(stub.len());
            if let Val::Obj(ref mut map) = msgs[idx] {
                if map.get("content").and_then(|v| v.as_str()).is_some() || !map.contains_key("parts") {
                    map.insert("content".to_string(), jstr(stub));
                } else if let Some(Val::Arr(ref mut parts)) = map.get_mut("parts") {
                    for p in parts.iter_mut() {
                        if let Val::Obj(ref mut pm) = p {
                            if pm.contains_key("text") {
                                pm.insert("text".to_string(), jstr(&stub));
                                break;
                            }
                        }
                    }
                }
            }
            vaulted_count += 1;
        }
    }

    // OpenCode v2 `parts`-based tool results on assistant messages (only older than keep_recent).
    let mut part_tool_locs: Vec<(usize, usize)> = Vec::new();
    for (mi, m) in msgs.iter().enumerate() {
        if let Some(parts) = m.get("parts").and_then(|v| v.as_arr()) {
            for (pi, p) in parts.iter().enumerate() {
                if p.get("type").and_then(|v| v.as_str()) == Some("tool") {
                    part_tool_locs.push((mi, pi));
                }
            }
        }
    }
    if part_tool_locs.len() > keep_recent {
        let cutoff = part_tool_locs.len() - keep_recent;
        for &(mi, pi) in &part_tool_locs[..cutoff] {
            let tname = msgs[mi]
                .get("parts")
                .and_then(|v| v.as_arr())
                .and_then(|a| a.get(pi))
                .and_then(|p| p.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            if tname.starts_with("ctm_") {
                continue;
            }
            let out_opt = msgs[mi]
                .get("parts")
                .and_then(|v| v.as_arr())
                .and_then(|a| a.get(pi))
                .and_then(|p| p.get("state"))
                .and_then(|s| s.get("output"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if let Some(content) = out_opt {
                if content.len() >= min_chars && !content.starts_with("[ev:") {
                    let vref = store.vault.put(&tname, &content, None)?;
                    let stub = vref.stub_line();
                    saved_chars += content.len().saturating_sub(stub.len());
                    if let Val::Obj(ref mut mm) = msgs[mi] {
                        if let Some(Val::Arr(ref mut parts)) = mm.get_mut("parts") {
                            if let Some(Val::Obj(ref mut pm)) = parts.get_mut(pi) {
                                if let Some(Val::Obj(ref mut sm)) = pm.get_mut("state") {
                                    sm.insert("output".to_string(), jstr(stub));
                                    vaulted_count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut alert_injected = false;
    if inject_alert && !msgs.is_empty() {
        let tail_start = msgs.len().saturating_sub(4);
        if let Some(alert) = build_tail_scope_alert(store, &msgs[tail_start..]) {
            if let Some(&last_tool_idx) = tool_indices.last() {
                if let Val::Obj(ref mut map) = msgs[last_tool_idx] {
                    if let Some(existing) = map.get("content").and_then(|v| v.as_str()).map(str::to_string) {
                        if !existing.contains("---[Continuum Scope Alert:") {
                            map.insert("content".to_string(), jstr(format!("{}{}", existing, alert)));
                            alert_injected = true;
                        }
                    }
                }
            }
        }
    }

    Ok(jobj(vec![
        ("vaulted_count", jnum(vaulted_count as f64)),
        ("saved_chars", jnum(saved_chars as f64)),
        ("alert_injected", crate::json::jbool(alert_injected)),
        ("messages", Val::Arr(msgs)),
    ]))
}

/// WAL-first archive of raw transcript + deterministic delta extraction + Depth-1 packet recompile.
/// Never reads or feeds forward a prior summary.
pub fn ingest_transcript(
    store: &ContinuumStore,
    raw_json: &str,
    reason: &str,
) -> Result<Val, String> {
    store.ensure_initialized()?;
    let cfg = store.load_config();
    let root = json::parse(raw_json)?;
    let msgs = extract_messages_array(&root).unwrap_or_default();
    let ep_id = store.bump_episode_seq()?;

    // 1. WAL-First verbatim archive of the raw transcript.
    fs::create_dir_all(store.episodes_dir()).map_err(|e| format!("mkdir episodes: {}", e))?;
    let ep_path = store.episodes_dir().join(format!("{}.jsonl", ep_id));
    let mut jsonl = String::new();
    for m in &msgs {
        jsonl.push_str(&m.to_json());
        jsonl.push('\n');
    }
    if jsonl.is_empty() {
        jsonl.push_str(&root.to_json());
        jsonl.push('\n');
    }
    atomic_write(&ep_path, &jsonl)?;

    // 2. Vault oversized tool outputs & detect non-zero failures deterministically.
    let id_to_name = build_tool_name_map(&msgs);
    let mut vaulted_count = 0usize;
    let mut failure_evs: Vec<String> = Vec::new();
    for m in &msgs {
        if is_tool_role(m) {
            let txt = msg_text(m);
            let cid = m.get("tool_call_id").and_then(|v| v.as_str()).unwrap_or("");
            let tname = id_to_name.get(cid).map(|s| s.as_str()).unwrap_or("tool");
            if txt.len() >= cfg.mask_tool_min_chars && !txt.starts_with("[ev:") {
                let vref = store.vault.put(tname, &txt, None)?;
                vaulted_count += 1;
                if vref.headline.contains("error")
                    || vref.headline.contains("Error")
                    || vref.headline.contains("FAIL")
                    || vref.headline.contains("panicked")
                {
                    failure_evs.push(vref.id);
                }
            }
        }
    }

    // 3. Deterministic delta checkpoint note (never mutates curated L0 anchor).
    let touched = extract_paths_from_messages(&msgs);
    let active_task_id = store.load_tasks().active_task().map(|t| t.id.clone());
    let summary_line = if failure_evs.is_empty() {
        format!(
            "Archived {} messages ({}, {} vaulted) — reason={}",
            msgs.len(),
            ep_id,
            vaulted_count,
            reason
        )
    } else {
        format!(
            "Archived {} messages ({}, {} vaulted; failure evidence: {}) — reason={}",
            msgs.len(),
            ep_id,
            vaulted_count,
            failure_evs.iter().take(3).map(|e| format!("ev:{}", e)).collect::<Vec<_>>().join(", "),
            reason
        )
    };
    let _ = store.append_record(
        "checkpoint",
        &summary_line,
        "",
        Vec::new(),
        None,
        failure_evs.first().cloned(),
        active_task_id,
        "Continue active task using compiled canonical state; recall ev:<id> if raw details are needed.",
        None,
        None,
        touched.into_iter().take(12).collect(),
    )?;

    // 4. Recompile Depth-1 packet strictly from canonical ground-truth ledger.
    let compiled = compile_packet(store)?;
    Ok(jobj(vec![
        ("episode_id", jstr(&ep_id)),
        ("archived_messages", jnum(msgs.len() as f64)),
        ("vaulted_count", jnum(vaulted_count as f64)),
        ("packet_tokens", jnum(compiled.estimated_tokens as f64)),
        ("packet_budget", jnum(compiled.budget_tokens as f64)),
        ("included_ids", Val::Arr(compiled.included_ids.iter().map(|s| jstr(s)).collect())),
        ("summary", jstr(compiled.markdown)),
    ]))
}
