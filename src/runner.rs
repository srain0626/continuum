//! Autonomous Clean-Room Episode Runner (`continuum run`).
//! Executes ready DAG tasks one at a time in fresh bounded-context episodes (`O(1)` base tokens).
//! Default worker: direct Ferrum OpenAI `/v1/chat/completions` loop.
//! Alternate worker: `opencode run --archived --agent continuum`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::compiler::compile_packet;
use crate::hash::estimate_tokens;
use crate::json::{self, atomic_write, headless_command, http_json, jnum, jobj, jstr, truncate_chars, Val};
use crate::ledger::ContinuumStore;
use crate::mcp::{exec_ctm_tool, run_verify_cmd};
use crate::transcript::{ingest_transcript, prune_messages_json};

#[derive(Clone, Debug)]
pub struct RunOptions {
    pub worker: String, // ferrum | opencode
    pub api_base: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub max_tasks: usize,
    pub max_turns: usize,
    pub max_retries: usize,
    pub dry_run: bool,
    pub opencode_bin: Option<String>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            worker: "ferrum".to_string(),
            api_base: None,
            model: None,
            api_key: None,
            max_tasks: 20,
            max_turns: 24,
            max_retries: 2,
            dry_run: false,
            opencode_bin: None,
        }
    }
}

fn runner_tools_json() -> Val {
    let s = || jobj(vec![("type", jstr("string"))]);
    let b = || jobj(vec![("type", jstr("boolean"))]);
    let a = || jobj(vec![("type", jstr("array")), ("items", s())]);
    let i = || jobj(vec![("type", jstr("integer"))]);
    let fn_tool = |name: &str, desc: &str, props: Vec<(&str, Val)>, req: &[&str]| {
        let mut params = vec![
            ("type", jstr("object")),
            (
                "properties",
                Val::Obj(props.into_iter().map(|(k, v)| (k.to_string(), v)).collect()),
            ),
        ];
        if !req.is_empty() {
            params.push(("required", Val::Arr(req.iter().map(|r| jstr(*r)).collect())));
        }
        jobj(vec![
            ("type", jstr("function")),
            (
                "function",
                jobj(vec![
                    ("name", jstr(name)),
                    ("description", jstr(desc)),
                    ("parameters", jobj(params)),
                ]),
            ),
        ])
    };
    Val::Arr(vec![
        fn_tool("read_file", "Read text file lines.", vec![("path", s()), ("start", i()), ("end", i())], &["path"]),
        fn_tool("write_file", "Write full file content.", vec![("path", s()), ("content", s())], &["path", "content"]),
        fn_tool("replace_in_file", "Replace exact substring in file.", vec![("path", s()), ("old", s()), ("new", s())], &["path", "old", "new"]),
        fn_tool("run_cmd", "Run shell command in workspace.", vec![("cmd", s())], &["cmd"]),
        fn_tool("ctm_scope", "Get active ADRs, facts, and dead-ends for paths.", vec![("paths", a()), ("query", s())], &["paths"]),
        fn_tool("ctm_record", "Save decision/fact/dead_end/invariant/task.", vec![("kind", s()), ("text", s()), ("scope", a()), ("why", s()), ("supersedes", s())], &["kind", "text"]),
        fn_tool("ctm_recall", "Recall vaulted evidence by ev_id or search.", vec![("ev_id", s()), ("lines", s()), ("pattern", s()), ("query", s())], &[]),
        fn_tool("ctm_checkpoint", "Finish or hand off task; runs verify_cmd if done=true.", vec![("task_id", s()), ("summary", s()), ("next", s()), ("done", b())], &["summary"]),
    ])
}

fn resolve_ws_path(workspace: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    let norm = rel.replace('\\', "/");
    if norm.split('/').any(|seg| seg == "..") {
        return Err(format!("path traversal rejected: {}", rel));
    }
    Ok(workspace.join(norm))
}

fn exec_runner_tool(store: &ContinuumStore, name: &str, args: &Val) -> (String, bool) {
    match name {
        "read_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let full = match resolve_ws_path(&store.workspace, rel) {
                Ok(p) => p,
                Err(e) => return (e, false),
            };
            let Ok(raw) = fs::read_to_string(&full) else {
                return (format!("error: cannot read '{}'", rel), false);
            };
            let lines: Vec<&str> = raw.lines().collect();
            let start = args.get("start").and_then(|v| v.as_usize()).unwrap_or(1).max(1).saturating_sub(1);
            let end = args.get("end").and_then(|v| v.as_usize()).unwrap_or(lines.len().min(start + 200)).min(lines.len());
            let mut out = format!("[file:{} | {} lines]\n", rel, lines.len());
            for (i, ln) in lines.iter().enumerate().take(end).skip(start) {
                out.push_str(&format!("{:>4}: {}\n", i + 1, ln));
                if out.len() > 8000 {
                    out.push_str("... (truncated; pass start/end)\n");
                    break;
                }
            }
            (out, false)
        }
        "write_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let full = match resolve_ws_path(&store.workspace, rel) {
                Ok(p) => p,
                Err(e) => return (e, false),
            };
            match atomic_write(&full, content) {
                Ok(()) => (format!("wrote '{}' ({} bytes)", rel, content.len()), false),
                Err(e) => (format!("error: {}", e), false),
            }
        }
        "replace_in_file" => {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let old = args.get("old").and_then(|v| v.as_str()).unwrap_or("");
            let new = args.get("new").and_then(|v| v.as_str()).unwrap_or("");
            let full = match resolve_ws_path(&store.workspace, rel) {
                Ok(p) => p,
                Err(e) => return (e, false),
            };
            let Ok(raw) = fs::read_to_string(&full) else {
                return (format!("error: cannot read '{}'", rel), false);
            };
            if old.is_empty() || !raw.contains(old) {
                return (format!("error: target string not found in '{}'", rel), false);
            }
            let updated = raw.replacen(old, new, 1);
            match atomic_write(&full, &updated) {
                Ok(()) => (format!("replaced 1 occurrence in '{}'", rel), false),
                Err(e) => (format!("error: {}", e), false),
            }
        }
        "run_cmd" => {
            let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
            if cmd.trim().is_empty() {
                return ("error: empty cmd".to_string(), false);
            }
            let (code, output) = run_verify_cmd(&store.workspace, cmd);
            if output.len() > 2400 {
                if let Ok(vref) = store.vault.put(&format!("cmd:{}", truncate_chars(cmd, 24)), &output, Some(code)) {
                    let tail = truncate_chars(&output, 1600);
                    return (
                        format!("exit={}\n{}\n{}", code, tail, vref.stub_line()),
                        false,
                    );
                }
            }
            (format!("exit={}\n{}", code, output), false)
        }
        "ctm_scope" | "ctm_record" | "ctm_recall" | "ctm_checkpoint" => {
            let is_done = name == "ctm_checkpoint"
                && args.get("done").and_then(|v| v.as_bool()).unwrap_or(false);
            match exec_ctm_tool(store, name, args) {
                Ok(out) => (out, is_done),
                Err(e) => (format!("error: {}", e), false),
            }
        }
        other => (format!("error: unknown tool '{}'", other), false),
    }
}

fn estimate_messages_tokens(msgs: &[Val]) -> usize {
    msgs.iter().map(|m| estimate_tokens(&m.to_json())).sum()
}

fn make_msg(role: &str, content: &str) -> Val {
    jobj(vec![("role", jstr(role)), ("content", jstr(content))])
}

fn find_opencode_bin(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(s) = explicit.filter(|x| !x.trim().is_empty()) {
        let p = PathBuf::from(s);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(env_p) = std::env::var("OPENCODE_CLI") {
        let p = PathBuf::from(env_p);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let cli_root = PathBuf::from(appdata).join("ai.opencode.desktop").join("cli");
        if let Ok(entries) = fs::read_dir(&cli_root) {
            for ent in entries.flatten() {
                let candidate = ent.path().join("opencode-cli.exe");
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

pub fn run_episode_opencode(
    store: &ContinuumStore,
    task_id: &str,
    packet_md: &str,
    opts: &RunOptions,
) -> Result<(), String> {
    let bin = find_opencode_bin(opts.opencode_bin.as_deref())
        .ok_or_else(|| "opencode-cli.exe not found (pass --opencode-bin)".to_string())?;
    let prompt = format!(
        "Execute Continuum task {} strictly within this clean-room episode.\n\
         Call ctm_scope before editing files, record dead-ends/decisions with ctm_record, and finish with ctm_checkpoint(task_id=\"{}\", done=true, summary=\"...\").\n\n{}",
        task_id, task_id, packet_md
    );
    let mut cmd = headless_command(&bin.to_string_lossy());
    cmd.current_dir(&store.workspace)
        .args([
            "run",
            "--archived",
            "--agent",
            "continuum",
            "--auto",
            "--title",
            &format!("ctm:{}", task_id),
            &prompt,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd.output().map_err(|e| format!("spawn opencode: {}", e))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("opencode exited {:?}: {}", out.status.code(), truncate_chars(&err, 300)));
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct EpisodeStats {
    pub task_id: String,
    pub attempt: usize,
    pub start_prompt_tokens: usize,
    pub peak_prompt_tokens: usize,
    pub turns: usize,
    pub recompiles: usize,
    pub verified: bool,
}

pub fn run_episode_ferrum(
    store: &ContinuumStore,
    task_id: &str,
    attempt: usize,
    opts: &RunOptions,
) -> Result<EpisodeStats, String> {
    let cfg = store.load_config();
    let api_base = opts
        .api_base
        .as_deref()
        .unwrap_or(&cfg.ferrum_api_base)
        .trim_end_matches('/')
        .to_string();
    let model = opts
        .model
        .as_deref()
        .unwrap_or(&cfg.ferrum_model)
        .to_string();
    let url = format!("{}/chat/completions", api_base);
    let mut headers = Vec::new();
    if let Some(ref k) = opts.api_key {
        if !k.trim().is_empty() {
            headers.push(("Authorization".to_string(), format!("Bearer {}", k.trim())));
        }
    } else if let Ok(k) = std::env::var("FERRUM_API_KEY") {
        if !k.trim().is_empty() {
            headers.push(("Authorization".to_string(), format!("Bearer {}", k.trim())));
        }
    }

    let pkt = compile_packet(store)?;
    let sys_prompt = "You are Continuum Runner, a focused engineering agent operating inside a clean-room short-context episode.\n\
        Rules:\n\
        1. Read the compiled packet carefully; NEVER repeat any listed Dead-End.\n\
        2. Use read_file, write_file, replace_in_file, run_cmd to solve ONLY the Active Task.\n\
        3. Use ctm_record for failed attempts (kind=dead_end) or durable decisions/facts.\n\
        4. Call ctm_checkpoint(task_id, summary, done=true) once the task passes its verify command.";

    let tools = runner_tools_json();
    let tools_toks = estimate_tokens(&tools.to_json());
    let mut messages = vec![
        make_msg("system", sys_prompt),
        make_msg(
            "user",
            &format!(
                "Active Episode for task {} (attempt {}).\n\n{}",
                task_id, attempt, pkt.markdown
            ),
        ),
    ];
    let start_prompt_tokens = estimate_messages_tokens(&messages) + tools_toks;
    let mut peak_prompt_tokens = start_prompt_tokens;
    let mut recompiles = 0usize;
    let mut turns_done = 0usize;
    let mut checkpoint_done = false;

    for turn in 0..opts.max_turns {
        turns_done = turn + 1;
        let est = estimate_messages_tokens(&messages) + tools_toks;
        if est > peak_prompt_tokens {
            peak_prompt_tokens = est;
        }

        // Mid-episode bounded memory control:
        // 1) Vault-prune older bulky tool outputs at mask watermark (58%).
        if est >= cfg.mask_watermark_tokens {
            let payload = jobj(vec![("messages", Val::Arr(messages.clone()))]).to_json();
            if let Ok(pruned) = prune_messages_json(store, &payload, Some(cfg.keep_recent_tools), true) {
                if let Some(arr) = pruned.get("messages").and_then(|v| v.as_arr()) {
                    messages = arr.to_vec();
                }
            }
        }
        // 2) Non-recursive Depth-1 recompile at recompile watermark (73%).
        let est_after_prune = estimate_messages_tokens(&messages) + tools_toks;
        if est_after_prune >= cfg.recompile_watermark_tokens {
            let payload = jobj(vec![("messages", Val::Arr(messages.clone()))]).to_json();
            if let Ok(res) = ingest_transcript(store, &payload, "mid-episode-watermark") {
                let fresh_md = res.get("summary").and_then(|v| v.as_str()).unwrap_or("");
                let tail_keep = messages.len().saturating_sub(2);
                let mut rebuilt = vec![
                    messages[0].clone(),
                    make_msg("user", &format!("Recompiled canonical state (Depth-1):\n\n{}", fresh_md)),
                ];
                // Keep trailing clean boundary (avoid orphan leading `tool` message).
                let mut idx = tail_keep.max(2);
                while idx < messages.len()
                    && messages[idx].get("role").and_then(|v| v.as_str()) == Some("tool")
                {
                    idx += 1;
                }
                if idx < messages.len() {
                    rebuilt.extend_from_slice(&messages[idx..]);
                }
                messages = rebuilt;
                recompiles += 1;
            }
        }

        let req = jobj(vec![
            ("model", jstr(&model)),
            ("messages", Val::Arr(messages.clone())),
            ("tools", tools.clone()),
            ("temperature", jnum(0.2)),
            ("max_tokens", jnum(2048.0)),
            ("reasoning_effort", jstr("high")),
        ]);
        let (status, resp) = http_json("POST", &url, &headers, Some(&req), 180)?;
        if status >= 400 {
            return Err(format!("LLM HTTP {}: {}", status, truncate_chars(&resp.to_json(), 300)));
        }
        let msg = resp
            .get("choices")
            .and_then(|c| c.as_arr())
            .and_then(|a| a.first())
            .and_then(|x| x.get("message"))
            .ok_or_else(|| format!("malformed LLM response: {}", truncate_chars(&resp.to_json(), 240)))?;

        let content = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let tool_calls = msg
            .get("tool_calls")
            .and_then(|v| v.as_arr())
            .map(|a| a.to_vec())
            .unwrap_or_default();

        let mut amap = BTreeMap::new();
        amap.insert("role".to_string(), jstr("assistant"));
        amap.insert("content".to_string(), jstr(content));
        if !tool_calls.is_empty() {
            amap.insert("tool_calls".to_string(), Val::Arr(tool_calls.clone()));
        }
        messages.push(Val::Obj(amap));

        if tool_calls.is_empty() {
            break;
        }

        for tc in &tool_calls {
            let cid = tc.get("id").and_then(|v| v.as_str()).unwrap_or("call_0");
            let fname = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let arg_raw = tc.get("function").and_then(|f| f.get("arguments"));
            let arg_val = match arg_raw {
                Some(Val::Str(s)) => json::parse(&s).unwrap_or(Val::Obj(BTreeMap::new())),
                Some(Val::Obj(_)) => arg_raw.cloned().unwrap(),
                _ => Val::Obj(BTreeMap::new()),
            };
            let (out, done_hit) = exec_runner_tool(store, fname, &arg_val);
            messages.push(jobj(vec![
                ("role", jstr("tool")),
                ("tool_call_id", jstr(cid)),
                ("content", jstr(out)),
            ]));
            if done_hit {
                checkpoint_done = true;
            }
        }
        if checkpoint_done {
            break;
        }
    }

    // Always archive episode transcript (WAL) cleanly at episode end.
    let ep_payload = jobj(vec![("messages", Val::Arr(messages))]).to_json();
    let _ = ingest_transcript(store, &ep_payload, &format!("episode-end:{}", task_id));

    let verified = store
        .load_tasks()
        .tasks
        .iter()
        .find(|t| t.id == task_id)
        .map(|t| t.status == "done")
        .unwrap_or(false);

    Ok(EpisodeStats {
        task_id: task_id.to_string(),
        attempt,
        start_prompt_tokens,
        peak_prompt_tokens,
        turns: turns_done,
        recompiles,
        verified,
    })
}

pub fn run_autonomous(store: &ContinuumStore, opts: &RunOptions) -> Result<Vec<EpisodeStats>, String> {
    store.ensure_initialized()?;
    let mut all_stats = Vec::new();
    for _ in 0..opts.max_tasks {
        let board = store.load_tasks();
        let active_id = board
            .active_task()
            .filter(|t| t.status != "done")
            .map(|t| t.id.clone())
            .or_else(|| board.next_ready_task_id());
        let Some(tid) = active_id else {
            break;
        };
        let task = store.activate_task(&tid)?;
        let pkt = compile_packet(store)?;
        if opts.dry_run {
            all_stats.push(EpisodeStats {
                task_id: tid,
                attempt: 0,
                start_prompt_tokens: pkt.estimated_tokens,
                peak_prompt_tokens: pkt.estimated_tokens,
                turns: 0,
                recompiles: 0,
                verified: false,
            });
            break;
        }

        let mut passed = false;
        for attempt in 1..=(opts.max_retries + 1) {
            let stats = if opts.worker.eq_ignore_ascii_case("opencode") {
                let p = compile_packet(store)?;
                run_episode_opencode(store, &tid, &p.markdown, opts)?;
                let ok = store
                    .load_tasks()
                    .tasks
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.status == "done")
                    .unwrap_or(false);
                EpisodeStats {
                    task_id: tid.clone(),
                    attempt,
                    start_prompt_tokens: p.estimated_tokens,
                    peak_prompt_tokens: p.estimated_tokens,
                    turns: 1,
                    recompiles: 0,
                    verified: ok,
                }
            } else {
                run_episode_ferrum(store, &tid, attempt, opts)?
            };

            let mut ok = stats.verified;
            if !ok {
                if let Some(ref vc) = task.verify_cmd {
                    let (code, output) = run_verify_cmd(&store.workspace, vc);
                    let vref = store
                        .vault
                        .put(&format!("runner-verify:{}:a{}", tid, attempt), &output, Some(code))?;
                    if code == 0 {
                        let _ = exec_ctm_tool(
                            store,
                            "ctm_checkpoint",
                            &jobj(vec![
                                ("task_id", jstr(&tid)),
                                ("summary", jstr(format!("Passed verify_cmd on attempt {}", attempt))),
                                ("done", crate::json::jbool(true)),
                            ]),
                        );
                        ok = true;
                    } else {
                        // Record automatic DeadEnd so the next fresh clean-room episode avoids repeating it.
                        let _ = store.append_record(
                            "dead_end",
                            &format!(
                                "Task {} attempt {} failed verify_cmd `{}` (exit={}): {}",
                                tid, attempt, vc, code, vref.headline
                            ),
                            "Automatic verification failure captured by Continuum runner",
                            task.scope_paths.clone(),
                            None,
                            Some(vref.id),
                            Some(tid.clone()),
                            "",
                            Some(vc.clone()),
                            Some(false),
                            Vec::new(),
                        )?;
                    }
                }
            }

            let mut recorded = stats;
            recorded.verified = ok;
            all_stats.push(recorded);
            if ok {
                passed = true;
                break;
            }
        }
        if !passed {
            let mut b = store.load_tasks();
            if let Some(t) = b.tasks.iter_mut().find(|x| x.id == tid) {
                t.status = "blocked".to_string();
            }
            if b.active_task_id.as_deref() == Some(tid.as_str()) {
                b.active_task_id = None;
            }
            store.save_tasks(&b)?;
            return Err(format!("task {} failed after {} attempt(s) and was marked blocked", tid, opts.max_retries + 1));
        }
    }
    Ok(all_stats)
}
