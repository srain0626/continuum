//! Comprehensive offline unit & E2E integration tests covering all 5 Continuum invariants:
//! 1. L0 hard quota & demotion to L2
//! 2. 50-generation non-recursive Depth-1 recompile invariance (0 drift, bounded tokens)
//! 3. Lossless Evidence Vault (>85% reduction + exact recall) & SHA-256 Staleness Guard
//! 4. MCP schema budget (< 2,200 bytes) & full JSON-RPC lifecycle incl. verify gate
//! 5. Multi-task clean-room episode runner E2E with ephemeral mock OpenAI server

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use crate::json::{self, jobj, jstr, Val};
use crate::ledger::ContinuumStore;
use crate::mcp::{exec_ctm_tool, handle_mcp_rpc, tools_list_byte_len};
use crate::runner::{run_autonomous, RunOptions};
use crate::transcript::{ingest_transcript, prune_messages_json};

fn temp_ws(label: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "continuum_test_{}_{}_{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn test1_l0_hard_quota_and_l2_demotion() {
    let ws = temp_ws("l0_quota");
    let store = ContinuumStore::new(&ws);
    store.init("Build bounded-context agent memory", "16k", Some("demo")).unwrap();

    // Fill global invariant quota (12/12).
    for i in 1..=12 {
        let r = store.add_or_replace_invariant(&format!("Rule {}", i), None);
        assert!(r.is_ok(), "invariant {} should succeed: {:?}", i, r);
    }

    // 13th global invariant MUST be rejected with demotion / supersede guidance.
    let err = store
        .add_or_replace_invariant("Rule 13 must fail", None)
        .unwrap_err();
    assert!(err.contains("quota exceeded"), "unexpected err: {}", err);
    assert!(err.contains("supersedes="), "should guide supersede: {}", err);
    assert!(err.contains("scope="), "should guide L2 demotion: {}", err);

    // Replacing an existing invariant via supersedes MUST succeed.
    let rep = store
        .add_or_replace_invariant("Rule 12 updated", Some("INV-012"))
        .unwrap();
    assert_eq!(rep.id, "INV-012");

    // Path-scoped rule via ctm_record(kind="invariant", scope=["src/foo.rs"]) goes to L2 (0 L0 tokens).
    let l0_before = store.load_anchor().unwrap().l0_tokens();
    let msg = exec_ctm_tool(
        &store,
        "ctm_record",
        &jobj(vec![
            ("kind", jstr("invariant")),
            ("text", jstr("Never panic inside src/foo.rs parser")),
            ("scope", Val::Arr(vec![jstr("src/foo.rs")])),
        ]),
    )
    .unwrap();
    assert!(msg.contains("0 L0 tokens"), "expected L2 demotion message: {}", msg);
    assert_eq!(store.load_anchor().unwrap().l0_tokens(), l0_before);

    // Token ceiling check: single huge invariant must be rejected.
    let huge = "X".repeat(4000);
    let tok_err = store
        .add_or_replace_invariant(&huge, Some("INV-001"))
        .unwrap_err();
    assert!(tok_err.contains("token ceiling exceeded"), "got: {}", tok_err);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test2_fifty_generation_non_recursive_recompile_invariance() {
    let ws = temp_ws("fifty_gen");
    let store = ContinuumStore::new(&ws);
    store
        .init("Maintain exact invariants across 50 compactions", "16k", Some("horizon"))
        .unwrap();
    store
        .add_or_replace_invariant("EXACT_SYMBOL_ALPHA_9070 must never drift", None)
        .unwrap();
    store
        .add_or_update_task(
            Some("T50"),
            "M5",
            "Refactor transport layer",
            "Keep zero external crates and preserve wire format v2.",
            vec!["src/transport.rs".into()],
            vec![],
            None,
        )
        .unwrap();

    // ADR-0001 will be superseded by ADR-0002.
    let adr1 = store
        .append_record(
            "decision",
            "Use legacy HTTP/1.0 polling protocol",
            "initial draft",
            vec!["src/transport.rs".into()],
            None,
            None,
            Some("T50".into()),
            "",
            None,
            None,
            vec![],
        )
        .unwrap();
    let _adr2 = store
        .append_record(
            "decision",
            "Use persistent HTTP/1.1 keep-alive framing",
            "10x lower latency",
            vec!["src/transport.rs".into()],
            Some(adr1.id.clone()),
            None,
            Some("T50".into()),
            "",
            None,
            None,
            vec![],
        )
        .unwrap();
    store
        .append_record(
            "dead_end",
            "Dead-end: custom raw UDP framing dropped packets on Windows loopback",
            "packet loss on loopback",
            vec!["src/transport.rs".into()],
            None,
            None,
            Some("T50".into()),
            "",
            None,
            None,
            vec![],
        )
        .unwrap();

    // Simulate 50 consecutive compactions / episode archives.
    let mut last_md = String::new();
    let mut last_toks = 0usize;
    for gen in 1..=50 {
        let dummy_log = format!(
            "generation {} verbose build output line\n{}",
            gen,
            "ok compiling module xyz\n".repeat(40)
        );
        let transcript = jobj(vec![(
            "messages",
            Val::Arr(vec![
                jobj(vec![("role", jstr("user")), ("content", jstr(format!("step {}", gen)))]),
                jobj(vec![("role", jstr("tool")), ("tool_call_id", jstr("c1")), ("content", jstr(dummy_log))]),
            ]),
        )])
        .to_json();
        let res = ingest_transcript(&store, &transcript, &format!("gen-{}", gen)).unwrap();
        last_toks = res.get("packet_tokens").unwrap().as_usize().unwrap();
        last_md = res.get("summary").unwrap().as_str().unwrap().to_string();
        assert!(
            last_toks <= 1400,
            "generation {} exceeded 1400 tok budget: {}",
            gen,
            last_toks
        );
    }

    // Exact invariants, active ADR-0002, and Dead-End MUST survive 50 generations with 0 drift.
    assert!(last_md.contains("EXACT_SYMBOL_ALPHA_9070 must never drift"));
    assert!(last_md.contains("Use persistent HTTP/1.1 keep-alive framing"));
    assert!(last_md.contains("custom raw UDP framing dropped packets"));
    // Superseded ADR-0001 MUST NOT leak into the packet.
    assert!(!last_md.contains("Use legacy HTTP/1.0 polling protocol"));
    assert!(last_toks <= 1400);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test3_lossless_vault_and_staleness_guard() {
    let ws = temp_ws("vault_stale");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/a.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

    let store = ContinuumStore::new(&ws);
    store.init("Verify vault & staleness", "16k", None).unwrap();

    // Build a 500-line log with a unique marker at lines 120..135.
    let mut big_lines = Vec::new();
    for i in 1..=500 {
        if i == 127 {
            big_lines.push("error[E0382]: UNIQUE_BORROW_MOVE_MARKER_127".to_string());
        } else {
            big_lines.push(format!("compiling crate_item_{:04} ... ok", i));
        }
    }
    let big_log = big_lines.join("\n");
    let orig_len = big_log.len();

    let mut msgs = vec![
        jobj(vec![("role", jstr("system")), ("content", jstr("sys"))]),
        jobj(vec![("role", jstr("assistant")), ("tool_calls", Val::Arr(vec![jobj(vec![("id", jstr("tc0")), ("function", jobj(vec![("name", jstr("cargo_test"))]))])]))]),
        jobj(vec![("role", jstr("tool")), ("tool_call_id", jstr("tc0")), ("content", jstr(&big_log))]),
    ];
    // Add 6 newer tool calls so tc0 falls behind keep_recent=6.
    for i in 1..=6 {
        msgs.push(jobj(vec![("role", jstr("tool")), ("tool_call_id", jstr(format!("tc{}", i))), ("content", jstr("ok"))]));
    }
    let pruned = prune_messages_json(&store, &jobj(vec![("messages", Val::Arr(msgs))]).to_json(), Some(6), false).unwrap();
    let saved_chars = pruned.get("saved_chars").unwrap().as_usize().unwrap();
    assert!(
        saved_chars as f64 / orig_len as f64 > 0.85,
        "expected >85% reduction, saved {}/{}",
        saved_chars,
        orig_len
    );
    let stub = pruned.get("messages").unwrap().as_arr().unwrap()[2]
        .get("content")
        .unwrap()
        .as_str()
        .unwrap();
    assert!(stub.starts_with("[ev:"));
    assert!(stub.contains("UNIQUE_BORROW_MOVE_MARKER_127"));

    // Extract ev_id and recall lines 120..135 bit-identically.
    let ev_id = stub.strip_prefix("[ev:").unwrap().split(' ').next().unwrap();
    let recalled = store.vault.recall(ev_id, Some((120, 135)), None, 6000).unwrap();
    assert!(recalled.contains("127: error[E0382]: UNIQUE_BORROW_MOVE_MARKER_127"));
    assert!(recalled.contains("120: compiling crate_item_0120 ... ok"));
    assert!(recalled.contains("135: compiling crate_item_0135 ... ok"));

    // Record a Fact scoped to src/a.rs, verify fresh -> modify src/a.rs -> verify STALE tag.
    exec_ctm_tool(
        &store,
        "ctm_record",
        &jobj(vec![
            ("kind", jstr("fact")),
            ("text", jstr("v() returns 1")),
            ("scope", Val::Arr(vec![jstr("src/a.rs")])),
        ]),
    )
    .unwrap();
    let fresh = exec_ctm_tool(
        &store,
        "ctm_scope",
        &jobj(vec![("paths", Val::Arr(vec![jstr("src/a.rs")]))]),
    )
    .unwrap();
    assert!(!fresh.contains("[STALE:"));

    fs::write(ws.join("src/a.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
    let stale = exec_ctm_tool(
        &store,
        "ctm_scope",
        &jobj(vec![("paths", Val::Arr(vec![jstr("src/a.rs")]))]),
    )
    .unwrap();
    assert!(stale.contains("[STALE: src/a.rs modified since record"), "got: {}", stale);

    // JIT tail alert check: touching src/a.rs surfaces the alert on the last tool message only.
    let alert_msgs = jobj(vec![(
        "messages",
        Val::Arr(vec![
            jobj(vec![("role", jstr("system")), ("content", jstr("frozen"))]),
            jobj(vec![("role", jstr("tool")), ("tool_call_id", jstr("t1")), ("content", jstr("read src/a.rs"))]),
        ]),
    )])
    .to_json();
    let alerted = prune_messages_json(&store, &alert_msgs, Some(6), true).unwrap();
    assert_eq!(alerted.get("alert_injected").unwrap().as_bool(), Some(true));
    assert_eq!(
        alerted.get("messages").unwrap().as_arr().unwrap()[0].get("content").unwrap().as_str(),
        Some("frozen")
    );
    let tail_c = alerted.get("messages").unwrap().as_arr().unwrap()[1].get("content").unwrap().as_str().unwrap();
    assert!(tail_c.contains("[Continuum Scope Alert:"));
    assert!(tail_c.contains("[STALE:"));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test4_mcp_schema_budget_and_verify_gate() {
    let (bytes, toks) = tools_list_byte_len();
    assert!(bytes < 2200, "MCP tools/list JSON too large: {} bytes ({} tok)", bytes, toks);

    let ws = temp_ws("mcp_proto");
    let store = ContinuumStore::new(&ws);

    let init_resp = handle_mcp_rpc(
        &store,
        &jobj(vec![
            ("jsonrpc", jstr("2.0")),
            ("id", json::jnum(1.0)),
            ("method", jstr("initialize")),
            ("params", jobj(vec![("protocolVersion", jstr("2024-11-05"))])),
        ]),
    )
    .unwrap();
    assert_eq!(init_resp.get("result").unwrap().get("serverInfo").unwrap().get("name").unwrap().as_str(), Some("continuum"));

    // Notification returns None.
    assert!(handle_mcp_rpc(&store, &jobj(vec![("jsonrpc", jstr("2.0")), ("method", jstr("notifications/initialized"))])).is_none());

    let list_resp = handle_mcp_rpc(
        &store,
        &jobj(vec![("jsonrpc", jstr("2.0")), ("id", json::jnum(2.0)), ("method", jstr("tools/list"))]),
    )
    .unwrap();
    assert_eq!(list_resp.get("result").unwrap().get("tools").unwrap().as_arr().unwrap().len(), 5);

    // Initialize + register task with verify_cmd checking for file `done.flag`.
    exec_ctm_tool(&store, "ctm_status", &jobj(vec![("action", jstr("init")), ("goal", jstr("Verify gate")), ("profile", jstr("16k"))])).unwrap();
    let vcmd = if cfg!(windows) { "if exist done.flag (exit 0) else (exit 1)" } else { "test -f done.flag" };
    exec_ctm_tool(
        &store,
        "ctm_record",
        &jobj(vec![
            ("kind", jstr("task")),
            ("task_id", jstr("T1")),
            ("title", jstr("Create done flag")),
            ("text", jstr("Create done.flag")),
            ("verify_cmd", jstr(vcmd)),
        ]),
    )
    .unwrap();

    // Failing verify_cmd MUST refuse done transition.
    let fail_res = exec_ctm_tool(
        &store,
        "ctm_checkpoint",
        &jobj(vec![("task_id", jstr("T1")), ("summary", jstr("premature")), ("done", json::jbool(true))]),
    );
    assert!(fail_res.is_err());
    assert!(fail_res.unwrap_err().contains("Verification gate FAILED"));
    assert_eq!(store.load_tasks().tasks[0].status, "in_progress");

    // Passing verify_cmd advances task to done.
    fs::write(ws.join("done.flag"), "ok").unwrap();
    let ok_res = exec_ctm_tool(
        &store,
        "ctm_checkpoint",
        &jobj(vec![("task_id", jstr("T1")), ("summary", jstr("created flag")), ("done", json::jbool(true))]),
    )
    .unwrap();
    assert!(ok_res.contains("verify=PASS"));
    assert_eq!(store.load_tasks().tasks[0].status, "done");

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test5_autonomous_clean_room_runner_mock_llm_e2e() {
    let ws = temp_ws("runner_e2e");
    let store = ContinuumStore::new(&ws);
    store.init("Build 3-step module", "16k", Some("mockproj")).unwrap();

    let v1 = if cfg!(windows) { "findstr /C:\"STEP1_OK\" out.txt >nul" } else { "grep -q STEP1_OK out.txt" };
    let v2 = if cfg!(windows) { "findstr /C:\"STEP2_FIXED\" out.txt >nul" } else { "grep -q STEP2_FIXED out.txt" };
    let v3 = if cfg!(windows) { "findstr /C:\"STEP3_DONE\" out.txt >nul" } else { "grep -q STEP3_DONE out.txt" };

    store.add_or_update_task(Some("T1"), "M1", "Write step 1", "Put STEP1_OK in out.txt", vec!["out.txt".into()], vec![], Some(v1.into())).unwrap();
    store.add_or_update_task(Some("T2"), "M1", "Write step 2", "Put STEP2_FIXED in out.txt", vec!["out.txt".into()], vec!["T1".into()], Some(v2.into())).unwrap();
    store.add_or_update_task(Some("T3"), "M2", "Write step 3", "Put STEP3_DONE in out.txt", vec!["out.txt".into()], vec!["T2".into()], Some(v3.into())).unwrap();

    // Ephemeral mock OpenAI /v1/chat/completions server on 127.0.0.1:0.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let step = Arc::new(AtomicUsize::new(0));
    let step_c = Arc::clone(&step);

    let srv = thread::spawn(move || {
        // Expect exactly 4 requests:
        // 0: T1 writes STEP1_OK
        // 1: T2 attempt 1 writes wrong value (STEP2_WRONG) -> verify fails -> auto DeadEnd DE-0001
        // 2: T2 attempt 2 checks that DE-0001 is present in prompt, writes STEP2_FIXED
        // 3: T3 writes STEP3_DONE
        for _ in 0..4 {
            let Ok((mut stream, _)) = listener.accept() else { break };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let mut expected_total = usize::MAX;
            loop {
                let Ok(n) = stream.read(&mut tmp) else { break };
                if n == 0 { break; }
                buf.extend_from_slice(&tmp[..n]);
                if expected_total == usize::MAX {
                    if let Some(he) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let hdr = String::from_utf8_lossy(&buf[..he]);
                        let cl = hdr
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split_once(':'))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        expected_total = he + 4 + cl;
                    }
                }
                if buf.len() >= expected_total {
                    break;
                }
            }
            let body_str = buf
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|he| String::from_utf8_lossy(&buf[he + 4..]).into_owned())
                .unwrap_or_default();

            let idx = step_c.fetch_add(1, Ordering::SeqCst);
            let tool_call = match idx {
                0 => ("write_file", jobj(vec![("path", jstr("out.txt")), ("content", jstr("STEP1_OK\n"))])),
                1 => ("write_file", jobj(vec![("path", jstr("out.txt")), ("content", jstr("STEP2_WRONG\n"))])),
                2 => {
                    // Assert the clean-room retry episode received the automatic Dead-End from attempt 1!
                    assert!(
                        body_str.contains("DE-0001"),
                        "T2 retry episode must include automatic DeadEnd DE-0001!"
                    );
                    ("write_file", jobj(vec![("path", jstr("out.txt")), ("content", jstr("STEP2_FIXED\n"))]))
                }
                3 => ("write_file", jobj(vec![("path", jstr("out.txt")), ("content", jstr("STEP3_DONE\n"))])),
                _ => {
                    let resp = jobj(vec![(
                        "choices",
                        Val::Arr(vec![jobj(vec![(
                            "message",
                            jobj(vec![("role", jstr("assistant")), ("content", jstr("done"))]),
                        )])]),
                    )])
                    .to_json();
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    );
                    let _ = stream.write_all(raw.as_bytes());
                    break;
                }
            };
            let (tname, targs) = tool_call;
            let resp = jobj(vec![(
                "choices",
                Val::Arr(vec![jobj(vec![(
                    "message",
                    jobj(vec![
                        ("role", jstr("assistant")),
                        ("content", jstr("")),
                        (
                            "tool_calls",
                            Val::Arr(vec![jobj(vec![
                                ("id", jstr(format!("call_{}", idx))),
                                ("type", jstr("function")),
                                ("function", jobj(vec![("name", jstr(tname)), ("arguments", jstr(targs.to_json()))])),
                            ])]),
                        ),
                    ]),
                )])]),
            )])
            .to_json();
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp.len(),
                resp
            );
            let _ = stream.write_all(raw.as_bytes());
            let _ = stream.flush();
        }
    });

    // Note: max_turns=1 forces episode end after 1 tool call, letting runner verify_cmd gate fire.
    let opts = RunOptions {
        worker: "ferrum".to_string(),
        api_base: Some(format!("http://{}/v1", addr)),
        model: Some("mock-model".to_string()),
        max_tasks: 5,
        max_turns: 1,
        max_retries: 2,
        ..RunOptions::default()
    };
    let stats = run_autonomous(&store, &opts).unwrap();
    let _ = srv.join();

    // T1 (ok), T2 attempt 1 (fail -> DE-0001), T2 attempt 2 (ok), T3 (ok)
    assert_eq!(stats.len(), 4, "stats={:?}", stats);
    assert!(stats[0].verified && stats[0].task_id == "T1");
    assert!(!stats[1].verified && stats[1].task_id == "T2" && stats[1].attempt == 1);
    assert!(stats[2].verified && stats[2].task_id == "T2" && stats[2].attempt == 2);
    assert!(stats[3].verified && stats[3].task_id == "T3");

    // Starting prompt tokens must remain O(1) (< 2,500 tok) across all tasks.
    for st in &stats {
        assert!(
            st.start_prompt_tokens < 2500,
            "task {} start tokens too high: {}",
            st.task_id,
            st.start_prompt_tokens
        );
    }
    let board = store.load_tasks();
    assert!(board.tasks.iter().all(|t| t.status == "done"));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test6_installer_and_uninstaller_isolated() {
    use crate::installer::{execute_install, execute_uninstall, InstallOptions};

    let base = temp_ws("installer");
    let install_dir = base.join("app");
    let oc_dir = base.join("opencode");
    fs::create_dir_all(&oc_dir).unwrap();

    // Seed an existing opencode.json with custom provider + MCP server.
    let existing = r#"{
  "$schema": "https://opencode.ai/config.json",
  "providers": {
    "ferrum": {
      "name": "Local Ferrum",
      "models": { "qwen4-35b": { "name": "Qwen4 35B" } }
    }
  },
  "mcp": {
    "servers": {
      "fusion360": { "type": "remote", "url": "http://127.0.0.1:27182/mcp" }
    }
  }
}"#;
    fs::write(oc_dir.join("opencode.json"), existing).unwrap();

    let opts = InstallOptions {
        install_dir: Some(install_dir.clone()),
        opencode_config_dir: Some(oc_dir.clone()),
        no_path: true,
        no_opencode: false,
        with_opencode: true,
        api_base: Some("http://127.0.0.1:8080/v1".to_string()),
        skip_npm: true,
    };
    let manifest = execute_install(&opts).unwrap();
    assert_eq!(manifest.get("opencode_integrated").unwrap().as_bool(), Some(true));
    assert!(install_dir.join("bin").join(crate::installer::bin_name()).is_file());
    if cfg!(windows) {
        assert!(install_dir.join("bin").join("ctm.cmd").is_file());
    }
    assert!(oc_dir.join("plugins").join("continuum").join("index.ts").is_file());
    assert!(oc_dir.join("plugins").join("continuum").join("package.json").is_file());

    let merged_raw = fs::read_to_string(oc_dir.join("opencode.json")).unwrap();
    let merged = json::parse(&merged_raw).unwrap();
    assert!(merged.get("providers").and_then(|p| p.get("ferrum")).is_some());
    assert!(merged.get("mcp").and_then(|m| m.get("servers")).and_then(|s| s.get("fusion360")).is_some());
    assert!(merged.get("mcp").and_then(|m| m.get("servers")).and_then(|s| s.get("continuum")).is_some());
    assert_eq!(
        merged.get("agents").and_then(|a| a.get("continuum")).and_then(|c| c.get("model")).and_then(|m| m.as_str()),
        Some("ferrum/qwen4-35b#high")
    );

    execute_uninstall(&install_dir, &oc_dir, false, true, true).unwrap();
    assert!(!oc_dir.join("plugins").join("continuum").exists());
    let after = json::parse(&fs::read_to_string(oc_dir.join("opencode.json")).unwrap()).unwrap();
    assert!(after.get("mcp").and_then(|m| m.get("servers")).and_then(|s| s.get("fusion360")).is_some());
    assert!(after.get("mcp").and_then(|m| m.get("servers")).and_then(|s| s.get("continuum")).is_none());
    assert!(after.get("agents").and_then(|a| a.get("continuum")).is_none());

    let _ = fs::remove_dir_all(&base);
}
