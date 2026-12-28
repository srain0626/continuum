//! Ultra-lean stdio MCP (JSON-RPC 2.0) server exposing exactly 5 Continuum tools
//! (< 2,200 bytes / < 550 tokens total `tools/list` JSON budget).
//! Supports both newline-delimited JSON-RPC and `Content-Length:` header framing.

use std::io::{BufRead, Read, Write};
use std::process::Stdio;

use crate::compiler::compile_packet;
use crate::hash::estimate_tokens;
use crate::index::{match_scope, search_records, search_vault_meta};
use crate::json::{self, headless_command, jbool, jnum, jobj, jstr, redact_secrets, truncate_chars, Val};
use crate::ledger::{check_staleness, ContinuumStore};
use crate::vault::parse_line_range;

fn rpc_ok(id: &Val, result: Val) -> Val {
    jobj(vec![("jsonrpc", jstr("2.0")), ("id", id.clone()), ("result", result)])
}

fn rpc_err(id: &Val, code: i64, msg: &str) -> Val {
    jobj(vec![
        ("jsonrpc", jstr("2.0")),
        ("id", id.clone()),
        ("error", jobj(vec![("code", jnum(code as f64)), ("message", jstr(msg))])),
    ])
}

/// Exactly 5 compact tools — verified strictly under 2,200 bytes total JSON.
pub fn mcp_tools_list() -> Vec<Val> {
    let s = || jobj(vec![("type", jstr("string"))]);
    let b = || jobj(vec![("type", jstr("boolean"))]);
    let i = || jobj(vec![("type", jstr("integer"))]);
    let a = || jobj(vec![("type", jstr("array")), ("items", s())]);
    let tool = |name: &str, desc: &str, props: Vec<(&str, Val)>, req: &[&str]| {
        let mut schema = vec![
            ("type", jstr("object")),
            (
                "properties",
                Val::Obj(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            ),
        ];
        if !req.is_empty() {
            schema.push(("required", Val::Arr(req.iter().map(|r| jstr(*r)).collect())));
        }
        jobj(vec![
            ("name", jstr(name)),
            ("description", jstr(desc)),
            ("inputSchema", jobj(schema)),
        ])
    };
    vec![
        tool(
            "ctm_status",
            "Get Continuum status/packet or init/activate a task.",
            vec![("action", s()), ("task_id", s()), ("goal", s()), ("profile", s())],
            &[],
        ),
        tool(
            "ctm_record",
            "Save invariant, decision, fact, dead_end, or task to ledger.",
            vec![
                ("kind", s()),
                ("text", s()),
                ("scope", a()),
                ("why", s()),
                ("supersedes", s()),
                ("ev_id", s()),
                ("task_id", s()),
                ("title", s()),
                ("verify_cmd", s()),
                ("depends_on", a()),
            ],
            &["kind", "text"],
        ),
        tool(
            "ctm_scope",
            "Get active dead-ends, ADRs, and facts for file paths.",
            vec![("paths", a()), ("query", s())],
            &["paths"],
        ),
        tool(
            "ctm_recall",
            "Recall vaulted lines by ev_id or search ledger/vault.",
            vec![("ev_id", s()), ("lines", s()), ("pattern", s()), ("query", s()), ("limit", i())],
            &[],
        ),
        tool(
            "ctm_checkpoint",
            "Verify gate, log handoff, advance DAG, recompile packet.",
            vec![("task_id", s()), ("summary", s()), ("next", s()), ("done", b())],
            &["summary"],
        ),
    ]
}

pub fn run_verify_cmd(workspace: &std::path::Path, cmd: &str) -> (i32, String) {
    let mut c = if cfg!(windows) {
        let mut x = headless_command("cmd.exe");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Avoid MSVCRT backslash-escaping of inner quotes by passing raw `/S /C "<cmd>"`.
            x.raw_arg(format!("/S /C \"{}\"", cmd));
        }
        x
    } else {
        let mut x = headless_command("sh");
        x.args(["-c", cmd]);
        x
    };
    c.current_dir(workspace)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    match c.output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(-1);
            let mut combined = String::new();
            let so = String::from_utf8_lossy(&out.stdout);
            let se = String::from_utf8_lossy(&out.stderr);
            if !so.is_empty() {
                combined.push_str(&so);
            }
            if !se.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&se);
            }
            (code, redact_secrets(&combined))
        }
        Err(e) => (-1, format!("failed to spawn verify_cmd '{}': {}", cmd, e)),
    }
}

pub fn exec_ctm_tool(store: &ContinuumStore, name: &str, args: &Val) -> Result<String, String> {
    let arr_str = |k: &str| -> Vec<String> {
        args.get(k)
            .and_then(|v| v.as_arr())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    };
    match name {
        "ctm_status" => {
            let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("view");
            match action {
                "init" => {
                    let goal = args.get("goal").and_then(|v| v.as_str()).unwrap_or("Long-horizon project");
                    let profile = args.get("profile").and_then(|v| v.as_str()).unwrap_or("16k");
                    store.init(goal, profile, None)?;
                    let pkt = compile_packet(store)?;
                    Ok(format!(
                        "initialized .continuum/ (profile={}, packet={} / {} tok)\n\n{}",
                        profile, pkt.estimated_tokens, pkt.budget_tokens, pkt.markdown
                    ))
                }
                "activate" => {
                    let tid = args
                        .get("task_id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| "ctm_status(action=\"activate\") requires task_id".to_string())?;
                    let t = store.activate_task(tid)?;
                    let pkt = compile_packet(store)?;
                    Ok(format!(
                        "activated {} ({}) — packet={} / {} tok\n\n{}",
                        t.id, t.title, pkt.estimated_tokens, pkt.budget_tokens, pkt.markdown
                    ))
                }
                "packet" => {
                    let pkt = compile_packet(store)?;
                    Ok(pkt.markdown)
                }
                _ => {
                    if !store.is_initialized() {
                        return Ok("Continuum not initialized in this workspace. Call ctm_status(action=\"init\", goal=\"...\") or run `continuum init`.".to_string());
                    }
                    let cfg = store.load_config();
                    let anchor = store.load_anchor()?;
                    let board = store.load_tasks();
                    let active = store.load_active_records();
                    let done_n = board.tasks.iter().filter(|t| t.status == "done").count();
                    let cur = board.active_task().map(|t| format!("{} ({})", t.id, t.title)).unwrap_or_else(|| "none".to_string());
                    let pkt = compile_packet(store)?;
                    let de_n = active.iter().filter(|r| r.kind == "dead_end").count();
                    let adr_n = active.iter().filter(|r| r.kind == "decision").count();
                    let fact_n = active.iter().filter(|r| r.kind == "fact").count();
                    Ok(format!(
                        "profile={} | L0={}/{} tok ({}/{} inv) | packet={}/{} tok | tasks={}/{} done | active={} | ledger: {} ADR, {} fact, {} dead_end | vault={} items\n\n{}",
                        cfg.profile,
                        anchor.l0_tokens(),
                        cfg.l0_max_tokens,
                        anchor.global_invariants.len(),
                        cfg.max_global_invariants,
                        pkt.estimated_tokens,
                        pkt.budget_tokens,
                        done_n,
                        board.tasks.len(),
                        cur,
                        adr_n,
                        fact_n,
                        de_n,
                        store.vault.list_meta().len(),
                        pkt.markdown
                    ))
                }
            }
        }
        "ctm_record" => {
            store.ensure_initialized()?;
            let kind = args.get("kind").and_then(|v| v.as_str()).unwrap_or("").trim().to_ascii_lowercase();
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
            if text.is_empty() {
                return Err("ctm_record requires non-empty 'text'".to_string());
            }
            let scope = arr_str("scope");
            let why = args.get("why").and_then(|v| v.as_str()).unwrap_or("");
            let supersedes = args.get("supersedes").and_then(|v| v.as_str()).map(str::to_string);
            let ev_id = args.get("ev_id").and_then(|v| v.as_str()).map(str::to_string);

            match kind.as_str() {
                "invariant" => {
                    if !scope.is_empty() && !scope.iter().all(|s| s == "*") {
                        // Demote path-scoped rule directly to L2 decision (0 L0 tokens).
                        let rec = store.append_record(
                            "decision",
                            text,
                            why,
                            scope,
                            supersedes,
                            ev_id,
                            None,
                            "",
                            None,
                            None,
                            Vec::new(),
                        )?;
                        let _ = compile_packet(store)?;
                        return Ok(format!("stored path-scoped rule in L2 as {} (0 L0 tokens used)", rec.id));
                    }
                    let inv = store.add_or_replace_invariant(text, supersedes.as_deref())?;
                    let anchor = store.load_anchor()?;
                    let cfg = store.load_config();
                    let _ = compile_packet(store)?;
                    Ok(format!(
                        "saved {} (L0: {}/{} tok, {}/{} inv)",
                        inv.id,
                        anchor.l0_tokens(),
                        cfg.l0_max_tokens,
                        anchor.global_invariants.len(),
                        cfg.max_global_invariants
                    ))
                }
                "task" => {
                    let tid = args.get("task_id").and_then(|v| v.as_str());
                    let title = args.get("title").and_then(|v| v.as_str()).unwrap_or(text);
                    let verify_cmd = args.get("verify_cmd").and_then(|v| v.as_str()).map(str::to_string);
                    let depends_on = arr_str("depends_on");
                    let t = store.add_or_update_task(tid, "M1", title, text, scope, depends_on, verify_cmd)?;
                    let _ = compile_packet(store)?;
                    Ok(format!("saved task {} ({}, status={})", t.id, t.title, t.status))
                }
                "decision" | "fact" | "dead_end" => {
                    let rec = store.append_record(
                        &kind,
                        text,
                        why,
                        scope,
                        supersedes,
                        ev_id,
                        store.load_tasks().active_task().map(|t| t.id.clone()),
                        "",
                        None,
                        None,
                        Vec::new(),
                    )?;
                    let _ = compile_packet(store)?;
                    Ok(format!(
                        "recorded {} ({}, scope={}, hashed_files={})",
                        rec.id,
                        rec.kind,
                        if rec.scope_paths.is_empty() { "*".to_string() } else { rec.scope_paths.join(",") },
                        rec.file_hashes.len()
                    ))
                }
                other => Err(format!(
                    "unknown kind '{}' (expected invariant|decision|fact|dead_end|task)",
                    other
                )),
            }
        }
        "ctm_scope" => {
            store.ensure_initialized()?;
            let paths = arr_str("paths");
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let active = store.load_active_records();
            let mut matched = Vec::new();
            for r in &active {
                if !matches!(r.kind.as_str(), "dead_end" | "decision" | "fact") {
                    continue;
                }
                if match_scope(&r.scope_paths, &paths) {
                    matched.push(r);
                }
            }
            if matched.is_empty() && !query.trim().is_empty() {
                let hits = search_records(&active, query, &paths, 8);
                for (_, r) in hits {
                    if matches!(r.kind.as_str(), "dead_end" | "decision" | "fact") {
                        matched.push(r);
                    }
                }
            }
            if matched.is_empty() {
                return Ok(format!("(no scoped Dead-Ends, ADRs, or Facts for [{}])", paths.join(", ")));
            }
            // Dead-ends first so pitfalls are impossible to miss.
            matched.sort_by_key(|r| match r.kind.as_str() {
                "dead_end" => 0,
                "decision" => 1,
                _ => 2,
            });
            let mut out = format!("Scope [{}]:\n", paths.join(", "));
            for r in matched.into_iter().take(12) {
                let stale = check_staleness(&store.workspace, r).tag();
                let ev = r.ev_id.as_deref().map(|e| format!(" [ev:{}]", e)).unwrap_or_default();
                let why = if r.why.is_empty() { String::new() } else { format!(" — {}", r.why) };
                out.push_str(&format!("- {} [{}]: {}{}{}{}\n", r.id, r.kind, r.text, why, ev, stale));
            }
            Ok(out.trim_end().to_string())
        }
        "ctm_recall" => {
            store.ensure_initialized()?;
            let limit = args.get("limit").and_then(|v| v.as_usize()).unwrap_or(8).clamp(1, 20);
            if let Some(ev_id) = args.get("ev_id").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
                let range = args.get("lines").and_then(|v| v.as_str()).and_then(parse_line_range);
                let pat = args.get("pattern").and_then(|v| v.as_str());
                return store.vault.recall(ev_id, range, pat, 6000);
            }
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let all = store.load_all_records();
            let rec_hits = search_records(&all, query, &[], limit);
            let vault_hits = search_vault_meta(&store.vault.list_meta(), query, limit.min(5));
            if rec_hits.is_empty() && vault_hits.is_empty() {
                return Ok("(no matching ledger records or vault evidence)".to_string());
            }
            let mut out = String::new();
            if !rec_hits.is_empty() {
                out.push_str("Ledger hits:\n");
                for (sc, r) in rec_hits {
                    let st = if r.status == "superseded" { " [SUPERSEDED]" } else { "" };
                    let stale = check_staleness(&store.workspace, r).tag();
                    let ev = r.ev_id.as_deref().map(|e| format!(" [ev:{}]", e)).unwrap_or_default();
                    out.push_str(&format!(
                        "- ({:.2}) {} [{}]{}: {}{}{}\n",
                        sc, r.id, r.kind, st, truncate_chars(&r.text, 140), ev, stale
                    ));
                }
            }
            if !vault_hits.is_empty() {
                out.push_str("Vault hits:\n");
                for (_, m) in vault_hits {
                    out.push_str(&format!("- {}\n", m.stub_line()));
                }
            }
            Ok(out.trim_end().to_string())
        }
        "ctm_checkpoint" => {
            store.ensure_initialized()?;
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("").trim();
            if summary.is_empty() {
                return Err("ctm_checkpoint requires non-empty 'summary'".to_string());
            }
            let next_act = args.get("next").and_then(|v| v.as_str()).unwrap_or("");
            let done = args.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
            let mut board = store.load_tasks();
            let tid = args
                .get("task_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| board.active_task().map(|t| t.id.clone()));

            let mut verify_cmd = None;
            let mut verify_ok = None;
            let mut verify_ev_id = None;

            if let Some(ref task_id) = tid {
                if let Some(t) = board.tasks.iter().find(|x| &x.id == task_id) {
                    if done {
                        if let Some(ref vc) = t.verify_cmd {
                            verify_cmd = Some(vc.clone());
                            let (code, output) = run_verify_cmd(&store.workspace, vc);
                            let vref = store.vault.put(&format!("verify:{}", task_id), &output, Some(code))?;
                            verify_ev_id = Some(vref.id.clone());
                            verify_ok = Some(code == 0);
                            if code != 0 {
                                // Record failed checkpoint and refuse `done` transition.
                                let _ = store.append_record(
                                    "checkpoint",
                                    &format!("Verify FAILED for {}: {}", task_id, summary),
                                    &format!("verify_cmd exit={}", code),
                                    t.scope_paths.clone(),
                                    None,
                                    Some(vref.id.clone()),
                                    Some(task_id.clone()),
                                    "Fix failure or record dead_end via ctm_record, then re-run ctm_checkpoint(done=true).",
                                    verify_cmd,
                                    Some(false),
                                    Vec::new(),
                                )?;
                                return Err(format!(
                                    "Verification gate FAILED for {} (exit={}): `{}`\nEvidence: {}\nTask remains in_progress. Fix the issue (or record a dead_end) and retry ctm_checkpoint(done=true).",
                                    task_id, code, vc, vref.stub_line()
                                ));
                            }
                        }
                    }
                }
            }

            let mut next_activated = None::<String>;
            if let Some(ref task_id) = tid {
                if let Some(pos) = board.tasks.iter().position(|x| &x.id == task_id) {
                    board.tasks[pos].summary = Some(truncate_chars(summary, 200));
                    if verify_ev_id.is_some() {
                        board.tasks[pos].last_verify_ev = verify_ev_id.clone();
                    }
                    if done {
                        board.tasks[pos].status = "done".to_string();
                        if board.active_task_id.as_deref() == Some(task_id.as_str()) {
                            board.active_task_id = None;
                        }
                        if let Some(nxt_id) = board.next_ready_task_id() {
                            if let Some(nt) = board.tasks.iter_mut().find(|x| x.id == nxt_id) {
                                nt.status = "in_progress".to_string();
                            }
                            board.active_task_id = Some(nxt_id.clone());
                            next_activated = Some(nxt_id);
                        }
                    }
                    store.save_tasks(&board)?;
                }
            }

            let cp = store.append_record(
                "checkpoint",
                summary,
                "",
                Vec::new(),
                None,
                verify_ev_id.clone(),
                tid.clone(),
                if next_act.is_empty() {
                    next_activated
                        .as_deref()
                        .map(|n| format!("Start clean-room episode for {}", n))
                        .unwrap_or_default()
                } else {
                    next_act.to_string()
                }
                .as_str(),
                verify_cmd,
                verify_ok,
                Vec::new(),
            )?;

            let pkt = compile_packet(store)?;
            let vnote = verify_ev_id
                .as_deref()
                .map(|e| format!(" | verify=PASS [ev:{}]", e))
                .unwrap_or_default();
            let anote = next_activated
                .as_deref()
                .map(|n| format!(" | next_active={}", n))
                .unwrap_or_default();
            Ok(format!(
                "checkpoint {} saved (task={}, done={}{}{} | packet={}/{} tok)\n\n{}",
                cp.id,
                tid.as_deref().unwrap_or("-"),
                done,
                vnote,
                anote,
                pkt.estimated_tokens,
                pkt.budget_tokens,
                pkt.markdown
            ))
        }
        other => Err(format!("unknown tool: {}", other)),
    }
}

pub fn handle_mcp_rpc(store: &ContinuumStore, req: &Val) -> Option<Val> {
    let method = req.get("method").and_then(|x| x.as_str()).unwrap_or("");
    let id = req.get("id").cloned()?;
    let params = req.get("params").cloned().unwrap_or(Val::Null);
    let resp = match method {
        "initialize" => {
            let pv = params
                .get("protocolVersion")
                .and_then(|x| x.as_str())
                .unwrap_or("2024-11-05");
            rpc_ok(
                &id,
                jobj(vec![
                    ("protocolVersion", jstr(pv)),
                    ("capabilities", jobj(vec![("tools", jobj(vec![]))])),
                    (
                        "serverInfo",
                        jobj(vec![("name", jstr("continuum")), ("version", jstr("0.1.0"))]),
                    ),
                ]),
            )
        }
        "ping" => rpc_ok(&id, jobj(vec![])),
        "tools/list" => rpc_ok(&id, jobj(vec![("tools", Val::Arr(mcp_tools_list()))])),
        "tools/call" => {
            let name = params.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(Val::Null);
            match exec_ctm_tool(store, name, &args) {
                Ok(txt) => rpc_ok(
                    &id,
                    jobj(vec![
                        ("content", Val::Arr(vec![jobj(vec![("type", jstr("text")), ("text", jstr(txt))])])),
                        ("isError", jbool(false)),
                    ]),
                ),
                Err(e) => rpc_ok(
                    &id,
                    jobj(vec![
                        ("content", Val::Arr(vec![jobj(vec![("type", jstr("text")), ("text", jstr(e))])])),
                        ("isError", jbool(true)),
                    ]),
                ),
            }
        }
        other => rpc_err(&id, -32601, &format!("method not found: {}", other)),
    };
    Some(resp)
}

pub fn tools_list_byte_len() -> (usize, usize) {
    let payload = jobj(vec![("tools", Val::Arr(mcp_tools_list()))]).to_json();
    (payload.len(), estimate_tokens(&payload))
}

pub fn serve_mcp_stdio(store: &ContinuumStore) -> i32 {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = std::io::BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else { break };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (body, framed) = if trimmed.to_ascii_lowercase().starts_with("content-length:") {
            let mut content_len = trimmed
                .split_once(':')
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return 0;
                }
                let t = line.trim();
                if t.is_empty() {
                    break;
                }
                if t.to_ascii_lowercase().starts_with("content-length:") {
                    if let Some((_, v)) = t.split_once(':') {
                        if let Ok(cl) = v.trim().parse::<usize>() {
                            content_len = cl;
                        }
                    }
                }
            }
            let mut buf = vec![0u8; content_len];
            if reader.read_exact(&mut buf).is_err() {
                break;
            }
            (String::from_utf8_lossy(&buf).into_owned(), true)
        } else {
            (trimmed.to_string(), false)
        };

        let resp = match json::parse(&body) {
            Ok(v) => handle_mcp_rpc(store, &v),
            Err(e) => Some(rpc_err(&Val::Null, -32700, &format!("parse error: {}", e))),
        };
        if let Some(r) = resp {
            let out_s = r.to_json();
            let mut out = stdout.lock();
            if framed {
                let _ = write!(out, "Content-Length: {}\r\n\r\n{}", out_s.len(), out_s);
            } else {
                let _ = writeln!(out, "{}", out_s);
            }
            let _ = out.flush();
        }
    }
    0
}
