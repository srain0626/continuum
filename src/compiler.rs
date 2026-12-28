//! Non-Recursive Deterministic Depth-1 Packet Compiler.
//! Compiles `.continuum/packet.current.md` strictly from canonical ground-truth state
//! (`anchor.json`, `tasks.json`, active materialized `ledger` records, live SHA-256
//! staleness checks, and the last 3 checkpoint handoff pointers).
//! NEVER reads a previous `packet.current.md` or any previous LLM summary.

use std::collections::BTreeMap;

use crate::hash::estimate_tokens;
use crate::index::match_scope;
use crate::json::{atomic_write, truncate_chars};
use crate::ledger::{check_staleness, ContinuumStore, LedgerRecord, TaskBoard};

#[derive(Clone, Debug)]
pub struct CompiledPacket {
    pub markdown: String,
    pub estimated_tokens: usize,
    pub included_ids: Vec<String>,
    pub dropped_count: usize,
    pub budget_tokens: usize,
}

fn render_roadmap_cursor(board: &TaskBoard) -> String {
    if board.tasks.is_empty() {
        return "(no tasks registered yet)\n".to_string();
    }
    let mut by_ms: BTreeMap<&str, Vec<&_>> = BTreeMap::new();
    for t in &board.tasks {
        by_ms.entry(t.milestone.as_str()).or_default().push(t);
    }
    let mut out = String::new();
    for (ms, list) in by_ms {
        let done_cnt = list.iter().filter(|t| t.status == "done").count();
        let active: Vec<&str> = list
            .iter()
            .filter(|t| t.status == "in_progress")
            .map(|t| t.id.as_str())
            .collect();
        let next_pending: Vec<&str> = list
            .iter()
            .filter(|t| t.status == "pending")
            .take(2)
            .map(|t| t.id.as_str())
            .collect();
        let blocked_cnt = list.iter().filter(|t| t.status == "blocked").count();
        out.push_str(&format!("- {}: {}/{} done", ms, done_cnt, list.len()));
        if !active.is_empty() {
            out.push_str(&format!(" | active: {}", active.join(",")));
        }
        if !next_pending.is_empty() {
            out.push_str(&format!(" | next: {}", next_pending.join(",")));
        }
        if blocked_cnt > 0 {
            out.push_str(&format!(" | blocked: {}", blocked_cnt));
        }
        out.push('\n');
    }
    out
}

fn format_record_line(workspace: &std::path::Path, r: &LedgerRecord, max_chars: usize) -> String {
    let stale = check_staleness(workspace, r).tag();
    let ev = r
        .ev_id
        .as_deref()
        .map(|e| format!(" [ev:{}]", e))
        .unwrap_or_default();
    let scope = if r.scope_paths.is_empty() {
        String::new()
    } else {
        format!(" ({})", r.scope_paths.join(","))
    };
    let why = if r.why.is_empty() {
        String::new()
    } else {
        format!(" — {}", truncate_chars(&r.why, 80))
    };
    let body = truncate_chars(&r.text, max_chars);
    format!("- {}{}: {}{}{}{}\n", r.id, scope, body, why, ev, stale)
}

pub fn compile_packet(store: &ContinuumStore) -> Result<CompiledPacket, String> {
    store.ensure_initialized()?;
    let cfg = store.load_config();
    let anchor = store.load_anchor()?;
    let board = store.load_tasks();
    let _ = store.materialize_view()?;
    let active_records = store.load_active_records();
    let budget = cfg.packet_max_tokens;

    let mut md = String::new();
    let mut included_ids = Vec::new();
    let mut dropped_count = 0usize;

    // 1. Pinned L0 Anchor (guaranteed priority, capped by config.l0_max_tokens).
    md.push_str("## [L0 Anchor — Pinned]\n");
    md.push_str(&anchor.render_l0());
    for inv in &anchor.global_invariants {
        included_ids.push(inv.id.clone());
    }

    // 2. Compact Roadmap Cursor (collapsed done counts).
    let cursor_block = format!("\n## [Roadmap Cursor]\n{}", render_roadmap_cursor(&board));
    if estimate_tokens(&md) + estimate_tokens(&cursor_block) <= budget {
        md.push_str(&cursor_block);
    } else {
        dropped_count += 1;
    }

    // 3. Active Task Contract.
    let active_task = board.active_task();
    let active_scopes: Vec<String> = active_task
        .map(|t| t.scope_paths.clone())
        .unwrap_or_default();
    if let Some(t) = active_task {
        let mut blk = format!("\n## [Active Task: {}]\n", t.id);
        blk.push_str(&format!("Title: {}\n", truncate_chars(&t.title, 120)));
        if !t.contract.is_empty() {
            blk.push_str(&format!("Contract: {}\n", truncate_chars(&t.contract, 320)));
        }
        if !t.scope_paths.is_empty() {
            blk.push_str(&format!("Scope: {}\n", t.scope_paths.join(", ")));
        }
        if let Some(ref vc) = t.verify_cmd {
            blk.push_str(&format!("Verify: `{}`\n", truncate_chars(vc, 140)));
        }
        if !t.depends_on.is_empty() {
            blk.push_str(&format!("DependsOn: {}\n", t.depends_on.join(", ")));
        }
        if estimate_tokens(&md) + estimate_tokens(&blk) <= budget {
            md.push_str(&blk);
            included_ids.push(t.id.clone());
        } else {
            dropped_count += 1;
        }
    }

    // Helper: reserve small headroom for the handoff tail so checkpoints fit cleanly.
    let trail_reserve = 180usize.min(budget / 6);

    // 4. Active Dead-Ends (highest priority after task contract — prevents repeated loops).
    let mut dead_ends: Vec<&LedgerRecord> = active_records
        .iter()
        .filter(|r| r.kind == "dead_end")
        .collect();
    // Prefer scoped matches first, then most recent.
    dead_ends.sort_by(|a, b| {
        let am = if active_scopes.is_empty() {
            false
        } else {
            match_scope(&a.scope_paths, &active_scopes)
        };
        let bm = if active_scopes.is_empty() {
            false
        } else {
            match_scope(&b.scope_paths, &active_scopes)
        };
        bm.cmp(&am).then_with(|| b.id.cmp(&a.id))
    });
    if !dead_ends.is_empty() {
        let hdr = "\n## [Active Dead-Ends — DO NOT REPEAT]\n";
        let mut section = String::new();
        for de in dead_ends {
            let matches_active = active_scopes.is_empty()
                || de.scope_paths.is_empty()
                || de.scope_paths.iter().any(|s| s == "*")
                || match_scope(&de.scope_paths, &active_scopes);
            if !matches_active {
                continue;
            }
            let ln = format_record_line(&store.workspace, de, 160);
            let next_tok = estimate_tokens(&md) + estimate_tokens(hdr) + estimate_tokens(&section) + estimate_tokens(&ln);
            if next_tok + trail_reserve <= budget {
                section.push_str(&ln);
                included_ids.push(de.id.clone());
            } else {
                dropped_count += 1;
            }
        }
        if !section.is_empty() {
            md.push_str(hdr);
            md.push_str(&section);
        }
    }

    // 5. Scoped Decisions & Verified Facts (only matching active scope or global "*").
    let mut scoped_df: Vec<&LedgerRecord> = active_records
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "decision" | "fact"))
        .filter(|r| {
            if active_scopes.is_empty() {
                r.scope_paths.is_empty() || r.scope_paths.iter().any(|s| s == "*")
            } else {
                r.scope_paths.is_empty()
                    || r.scope_paths.iter().any(|s| s == "*")
                    || match_scope(&r.scope_paths, &active_scopes)
            }
        })
        .collect();
    // Decisions first, then facts; newest first within each.
    scoped_df.sort_by(|a, b| {
        let ak = if a.kind == "decision" { 0 } else { 1 };
        let bk = if b.kind == "decision" { 0 } else { 1 };
        ak.cmp(&bk).then_with(|| b.id.cmp(&a.id))
    });
    if !scoped_df.is_empty() {
        let hdr = "\n## [Scoped Decisions & Facts]\n";
        let mut section = String::new();
        for rec in scoped_df {
            let ln = format_record_line(&store.workspace, rec, 150);
            let next_tok = estimate_tokens(&md) + estimate_tokens(hdr) + estimate_tokens(&section) + estimate_tokens(&ln);
            if next_tok + trail_reserve <= budget {
                section.push_str(&ln);
                included_ids.push(rec.id.clone());
            } else {
                dropped_count += 1;
            }
        }
        if !section.is_empty() {
            md.push_str(hdr);
            md.push_str(&section);
        }
    }

    // 6. Recent Handoff Trail (last 3 Checkpoint records only — strictly bounded).
    let mut cps: Vec<&LedgerRecord> = active_records
        .iter()
        .filter(|r| r.kind == "checkpoint")
        .collect();
    cps.sort_by(|a, b| b.id.cmp(&a.id));
    if !cps.is_empty() {
        let hdr = "\n## [Recent Handoffs]\n";
        let mut section = String::new();
        for cp in cps.into_iter().take(3) {
            let tid = cp.task_id.as_deref().unwrap_or("-");
            let vtag = match cp.verify_ok {
                Some(true) => " [PASS]",
                Some(false) => " [FAIL]",
                None => "",
            };
            let ev = cp
                .ev_id
                .as_deref()
                .map(|e| format!(" [ev:{}]", e))
                .unwrap_or_default();
            let nxt = if cp.next_action.is_empty() {
                String::new()
            } else {
                format!(" -> next: {}", truncate_chars(&cp.next_action, 90))
            };
            let ln = format!(
                "- {} ({}){}: {}{}{}\n",
                cp.id,
                tid,
                vtag,
                truncate_chars(&cp.text, 120),
                ev,
                nxt
            );
            let next_tok = estimate_tokens(&md) + estimate_tokens(hdr) + estimate_tokens(&section) + estimate_tokens(&ln);
            if next_tok <= budget {
                section.push_str(&ln);
                included_ids.push(cp.id.clone());
            } else {
                dropped_count += 1;
            }
        }
        if !section.is_empty() {
            md.push_str(hdr);
            md.push_str(&section);
        }
    }

    let tokens = estimate_tokens(&md);
    atomic_write(&store.packet_path(), &md)?;
    Ok(CompiledPacket {
        markdown: md,
        estimated_tokens: tokens,
        included_ids,
        dropped_count,
        budget_tokens: budget,
    })
}
