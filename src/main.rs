//! `continuum` — Zero-dependency bounded-context long-horizon project memory,
//! non-recursive Depth-1 context compiler, ultra-lean MCP server, and clean-room episode runner.

mod compiler;
mod hash;
mod index;
mod installer;
mod json;
mod ledger;
mod mcp;
mod runner;
mod transcript;
mod vault;

#[cfg(test)]
mod tests;

use std::io::Read;
use std::path::PathBuf;

use crate::compiler::compile_packet;
use crate::installer::{
    default_install_dir, default_opencode_config_dir, execute_install, execute_uninstall,
    run_doctor, InstallOptions,
};
use crate::json::{jnum, jobj, jstr, Val};
use crate::ledger::ContinuumStore;
use crate::mcp::{exec_ctm_tool, serve_mcp_stdio, tools_list_byte_len};
use crate::runner::{run_autonomous, RunOptions};
use crate::transcript::{ingest_transcript, prune_messages_json};

fn print_help() {
    println!(
        "continuum v0.1.0 — Bounded-context long-horizon memory & episode runner (zero external crates)\n\
         \n\
         Usage:\n\
           continuum init [--workspace DIR] [--goal \"...\"] [--profile 16k|32k|49k] [--name NAME]\n\
           continuum install [--install-dir DIR] [--no-path] [--no-opencode|--with-opencode] [--api-base URL] [-y]\n\
           continuum uninstall [--install-dir DIR] [--purge-data] [--no-path] [--remove-opencode]\n\
           continuum doctor [--workspace DIR] [--json]\n\
           continuum status [--workspace DIR] [--json]\n\
           continuum compile [--workspace DIR] [--json]\n\
           continuum record --kind invariant|decision|fact|dead_end|task --text \"...\"\n\
                            [--workspace DIR] [--scope p1,p2] [--why \"...\"] [--supersedes ID]\n\
                            [--ev-id ID] [--task-id ID] [--title \"...\"] [--verify-cmd \"...\"] [--depends-on T1,T2]\n\
           continuum scope <path1> [<path2>...] [--workspace DIR] [--query \"...\"]\n\
           continuum recall [--workspace DIR] [--ev ID] [--lines A..B] [--pattern P] [--query Q] [--limit N]\n\
           continuum vault-put [--workspace DIR] [--source LABEL] [--exit-code N]   (reads stdin)\n\
           continuum ingest-transcript [--workspace DIR] [--reason R] [--file PATH] (reads JSON)\n\
           continuum prune-messages [--workspace DIR] [--keep-recent N] [--no-alert] (reads stdin JSON)\n\
           continuum checkpoint [--workspace DIR] [--task-id ID] --summary \"...\" [--next \"...\"] [--done]\n\
           continuum mcp-serve [--workspace DIR]                                   (5-tool stdio MCP server)\n\
           continuum run [--workspace DIR] [--worker ferrum|opencode] [--api-base URL] [--model M]\n\
                         [--api-key KEY] [--max-tasks N] [--max-turns N] [--max-retries N] [--dry-run]"
    );
}

fn arg_val(args: &[String], names: &[&str]) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if names.contains(&args[i].as_str()) {
            return args.get(i + 1).cloned();
        }
        i += 1;
    }
    None
}

fn has_flag(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|a| names.contains(&a.as_str()))
}

fn positional(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if value_flags.contains(&a) {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        out.push(args[i].clone());
        i += 1;
    }
    out
}

fn split_csv(s: Option<String>) -> Vec<String> {
    s.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect()
}

fn read_stdin_all() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    s
}

fn resolve_workspace(args: &[String]) -> PathBuf {
    if let Some(w) = arg_val(args, &["-w", "--workspace"]) {
        PathBuf::from(w)
    } else if let Ok(env_w) = std::env::var("CONTINUUM_WORKSPACE") {
        if !env_w.trim().is_empty() {
            return PathBuf::from(env_w);
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_help();
        return;
    }
    let cmd = args[0].as_str();
    let rest = &args[1..];
    let ws = resolve_workspace(rest);
    let store = ContinuumStore::new(&ws);

    let res: Result<String, String> = match cmd {
        "install" => {
            let opts = InstallOptions {
                install_dir: arg_val(rest, &["--install-dir"]).map(PathBuf::from),
                opencode_config_dir: arg_val(rest, &["--opencode-dir"]).map(PathBuf::from),
                no_path: has_flag(rest, &["--no-path"]),
                no_opencode: has_flag(rest, &["--no-opencode"]),
                with_opencode: has_flag(rest, &["--with-opencode"]),
                api_base: arg_val(rest, &["--api-base"]),
                skip_npm: has_flag(rest, &["--skip-npm"]),
            };
            execute_install(&opts).map(|_| String::new())
        }
        "uninstall" => {
            let idir = arg_val(rest, &["--install-dir"])
                .map(PathBuf::from)
                .unwrap_or_else(default_install_dir);
            let odir = arg_val(rest, &["--opencode-dir"])
                .map(PathBuf::from)
                .unwrap_or_else(default_opencode_config_dir);
            execute_uninstall(
                &idir,
                &odir,
                has_flag(rest, &["--purge-data"]),
                has_flag(rest, &["--no-path"]),
                has_flag(rest, &["--remove-opencode"]),
            )
            .map(|_| String::new())
        }
        "doctor" => run_doctor(&store, has_flag(rest, &["--json"])),
        "init" => {
            let goal = arg_val(rest, &["--goal"]).unwrap_or_else(|| "Long-horizon project".to_string());
            let profile = arg_val(rest, &["--profile"]).unwrap_or_else(|| "16k".to_string());
            let name = arg_val(rest, &["--name"]);
            store
                .init(&goal, &profile, name.as_deref())
                .and_then(|_| compile_packet(&store))
                .map(|pkt| {
                    format!(
                        "Initialized {} (profile={}, packet={}/{} tok)\n\n{}",
                        store.state_dir.display(),
                        profile,
                        pkt.estimated_tokens,
                        pkt.budget_tokens,
                        pkt.markdown
                    )
                })
        }
        "status" => {
            if has_flag(rest, &["--json"]) {
                if !store.is_initialized() {
                    Ok(jobj(vec![("initialized", crate::json::jbool(false))]).to_json_pretty())
                } else {
                    let cfg = store.load_config();
                    let anchor = store.load_anchor().unwrap();
                    let board = store.load_tasks();
                    let pkt = compile_packet(&store);
                    let (mcp_bytes, mcp_toks) = tools_list_byte_len();
                    pkt.map(|p| {
                        jobj(vec![
                            ("initialized", crate::json::jbool(true)),
                            ("workspace", jstr(ws.to_string_lossy())),
                            ("profile", jstr(&cfg.profile)),
                            ("l0_tokens", jnum(anchor.l0_tokens() as f64)),
                            ("l0_max_tokens", jnum(cfg.l0_max_tokens as f64)),
                            ("invariants", jnum(anchor.global_invariants.len() as f64)),
                            ("max_global_invariants", jnum(cfg.max_global_invariants as f64)),
                            ("packet_tokens", jnum(p.estimated_tokens as f64)),
                            ("packet_budget", jnum(p.budget_tokens as f64)),
                            ("tasks_total", jnum(board.tasks.len() as f64)),
                            ("tasks_done", jnum(board.tasks.iter().filter(|t| t.status == "done").count() as f64)),
                            ("active_task_id", board.active_task().map(|t| jstr(&t.id)).unwrap_or(Val::Null)),
                            ("mcp_schema_bytes", jnum(mcp_bytes as f64)),
                            ("mcp_schema_tokens", jnum(mcp_toks as f64)),
                        ])
                        .to_json_pretty()
                    })
                }
            } else {
                exec_ctm_tool(&store, "ctm_status", &jobj(vec![("action", jstr("view"))]))
            }
        }
        "compile" => compile_packet(&store).map(|p| {
            if has_flag(rest, &["--json"]) {
                jobj(vec![
                    ("estimated_tokens", jnum(p.estimated_tokens as f64)),
                    ("budget_tokens", jnum(p.budget_tokens as f64)),
                    ("dropped_count", jnum(p.dropped_count as f64)),
                    ("included_ids", Val::Arr(p.included_ids.iter().map(|s| jstr(s)).collect())),
                    ("markdown", jstr(p.markdown)),
                ])
                .to_json_pretty()
            } else {
                p.markdown
            }
        }),
        "record" => {
            let kind = arg_val(rest, &["--kind"]).unwrap_or_default();
            let text = arg_val(rest, &["--text"]).unwrap_or_default();
            let scope = split_csv(arg_val(rest, &["--scope"]));
            let why = arg_val(rest, &["--why"]).unwrap_or_default();
            let supersedes = arg_val(rest, &["--supersedes"]);
            let ev_id = arg_val(rest, &["--ev-id"]);
            let task_id = arg_val(rest, &["--task-id"]);
            let title = arg_val(rest, &["--title"]);
            let verify_cmd = arg_val(rest, &["--verify-cmd"]);
            let depends_on = split_csv(arg_val(rest, &["--depends-on"]));
            let mut pairs = vec![
                ("kind", jstr(kind)),
                ("text", jstr(text)),
                ("why", jstr(why)),
            ];
            if !scope.is_empty() {
                pairs.push(("scope", Val::Arr(scope.into_iter().map(jstr).collect())));
            }
            if let Some(s) = supersedes { pairs.push(("supersedes", jstr(s))); }
            if let Some(e) = ev_id { pairs.push(("ev_id", jstr(e))); }
            if let Some(t) = task_id { pairs.push(("task_id", jstr(t))); }
            if let Some(t) = title { pairs.push(("title", jstr(t))); }
            if let Some(v) = verify_cmd { pairs.push(("verify_cmd", jstr(v))); }
            if !depends_on.is_empty() {
                pairs.push(("depends_on", Val::Arr(depends_on.into_iter().map(jstr).collect())));
            }
            exec_ctm_tool(&store, "ctm_record", &jobj(pairs))
        }
        "scope" => {
            let paths = positional(rest, &["-w", "--workspace", "--query"]);
            let query = arg_val(rest, &["--query"]).unwrap_or_default();
            exec_ctm_tool(
                &store,
                "ctm_scope",
                &jobj(vec![
                    ("paths", Val::Arr(paths.into_iter().map(jstr).collect())),
                    ("query", jstr(query)),
                ]),
            )
        }
        "recall" => {
            let mut pairs = Vec::new();
            if let Some(ev) = arg_val(rest, &["--ev", "--ev-id"]) { pairs.push(("ev_id", jstr(ev))); }
            if let Some(ln) = arg_val(rest, &["--lines"]) { pairs.push(("lines", jstr(ln))); }
            if let Some(pt) = arg_val(rest, &["--pattern"]) { pairs.push(("pattern", jstr(pt))); }
            if let Some(q) = arg_val(rest, &["--query"]) { pairs.push(("query", jstr(q))); }
            if let Some(l) = arg_val(rest, &["--limit"]).and_then(|x| x.parse::<usize>().ok()) {
                pairs.push(("limit", jnum(l as f64)));
            }
            exec_ctm_tool(&store, "ctm_recall", &jobj(pairs))
        }
        "vault-put" => {
            let src = arg_val(rest, &["--source"]).unwrap_or_else(|| "stdin".to_string());
            let ec = arg_val(rest, &["--exit-code"]).and_then(|x| x.parse::<i32>().ok());
            let content = read_stdin_all();
            store.ensure_initialized().and_then(|_| store.vault.put(&src, &content, ec)).map(|vr| vr.to_json().to_json())
        }
        "ingest-transcript" => {
            let reason = arg_val(rest, &["--reason"]).unwrap_or_else(|| "compaction".to_string());
            let raw = if let Some(fp) = arg_val(rest, &["--file"]) {
                std::fs::read_to_string(&fp).map_err(|e| format!("read {}: {}", fp, e))
            } else {
                Ok(read_stdin_all())
            };
            raw.and_then(|s| ingest_transcript(&store, &s, &reason)).map(|v| v.to_json())
        }
        "prune-messages" => {
            let keep = arg_val(rest, &["--keep-recent"]).and_then(|x| x.parse::<usize>().ok());
            let alert = !has_flag(rest, &["--no-alert"]);
            let raw = read_stdin_all();
            prune_messages_json(&store, &raw, keep, alert).map(|v| v.to_json())
        }
        "checkpoint" => {
            let summary = arg_val(rest, &["--summary"]).unwrap_or_default();
            let next = arg_val(rest, &["--next"]).unwrap_or_default();
            let done = has_flag(rest, &["--done"]);
            let mut pairs = vec![
                ("summary", jstr(summary)),
                ("next", jstr(next)),
                ("done", crate::json::jbool(done)),
            ];
            if let Some(tid) = arg_val(rest, &["--task-id"]) {
                pairs.push(("task_id", jstr(tid)));
            }
            exec_ctm_tool(&store, "ctm_checkpoint", &jobj(pairs))
        }
        "mcp-serve" => {
            std::process::exit(serve_mcp_stdio(&store));
        }
        "run" => {
            let opts = RunOptions {
                worker: arg_val(rest, &["--worker"]).unwrap_or_else(|| "ferrum".to_string()),
                api_base: arg_val(rest, &["--api-base"]),
                model: arg_val(rest, &["--model"]),
                api_key: arg_val(rest, &["--api-key"]),
                max_tasks: arg_val(rest, &["--max-tasks"]).and_then(|x| x.parse().ok()).unwrap_or(20),
                max_turns: arg_val(rest, &["--max-turns"]).and_then(|x| x.parse().ok()).unwrap_or(24),
                max_retries: arg_val(rest, &["--max-retries"]).and_then(|x| x.parse().ok()).unwrap_or(2),
                dry_run: has_flag(rest, &["--dry-run"]),
                opencode_bin: arg_val(rest, &["--opencode-bin"]),
            };
            run_autonomous(&store, &opts).map(|stats| {
                let items: Vec<Val> = stats
                    .iter()
                    .map(|st| {
                        jobj(vec![
                            ("task_id", jstr(&st.task_id)),
                            ("attempt", jnum(st.attempt as f64)),
                            ("start_prompt_tokens", jnum(st.start_prompt_tokens as f64)),
                            ("peak_prompt_tokens", jnum(st.peak_prompt_tokens as f64)),
                            ("turns", jnum(st.turns as f64)),
                            ("recompiles", jnum(st.recompiles as f64)),
                            ("verified", crate::json::jbool(st.verified)),
                        ])
                    })
                    .collect();
                Val::Arr(items).to_json_pretty()
            })
        }
        other => Err(format!("unknown subcommand '{}' (run `continuum --help`)", other)),
    };

    match res {
        Ok(out) => {
            println!("{}", out);
        }
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    }
}
