//! Cross-platform zero-dependency installer, uninstaller, and doctor checks.
//! Embeds the OpenCode v2 plugin so a standalone `continuum` binary can configure
//! `continuum` + `ctm` + OpenCode MCP/plugin/agent without needing a repo checkout.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::compiler::compile_packet;
use crate::json::{
    self, atomic_write, headless_command, http_request, iso_now, jbool, jnum, jobj, jstr, Val,
};
use crate::ledger::ContinuumStore;
use crate::mcp::tools_list_byte_len;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const OPENCODE_PLUGIN_PKG: &str = include_str!("../plugins/opencode/package.json");
const OPENCODE_PLUGIN_TS: &str = include_str!("../plugins/opencode/index.ts");

#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub install_dir: Option<PathBuf>,
    pub opencode_config_dir: Option<PathBuf>,
    pub no_path: bool,
    pub no_opencode: bool,
    pub with_opencode: bool,
    pub api_base: Option<String>,
    pub skip_npm: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            install_dir: None,
            opencode_config_dir: None,
            no_path: false,
            no_opencode: false,
            with_opencode: false,
            api_base: None,
            skip_npm: false,
        }
    }
}

pub fn user_home() -> PathBuf {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

pub fn default_install_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            if !la.trim().is_empty() {
                return PathBuf::from(la).join("Continuum");
            }
        }
        user_home().join(".continuum-app")
    }
    #[cfg(not(windows))]
    {
        user_home().join(".local").join("share").join("continuum")
    }
}

pub fn default_opencode_config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("opencode");
        }
    }
    user_home().join(".config").join("opencode")
}

pub fn bin_name() -> &'static str {
    if cfg!(windows) { "continuum.exe" } else { "continuum" }
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn register_user_path(bin_dir: &Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        let target = bin_dir.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "$t='{0}'; $cur=[Environment]::GetEnvironmentVariable('Path','User'); \
             $parts=@(); if($cur){{$parts=$cur -split ';' | Where-Object {{$_ -ne ''}}}}; \
             $exists=$parts | Where-Object {{ $_.TrimEnd('\\') -ieq $t.TrimEnd('\\') }}; \
             if(-not $exists){{ $new=($parts + $t) -join ';'; [Environment]::SetEnvironmentVariable('Path',$new,'User'); 'added' }} else {{ 'present' }}",
            target
        );
        let mut cmd = headless_command("powershell.exe");
        cmd.args(["-NoProfile", "-Command", &ps]);
        let out = cmd.output().map_err(|e| format!("PATH update spawn failed: {}", e))?;
        let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() {
            Ok(format!("user PATH ({})", if msg.is_empty() { "ok" } else { &msg }))
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let local_bin = user_home().join(".local").join("bin");
        fs::create_dir_all(&local_bin).map_err(|e| e.to_string())?;
        for name in ["continuum", "ctm"] {
            let src = bin_dir.join("continuum");
            let dst = local_bin.join(name);
            if dst.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&dst);
            }
            symlink(&src, &dst).map_err(|e| format!("symlink {}: {}", dst.display(), e))?;
        }
        let path_env = std::env::var("PATH").unwrap_or_default();
        if !path_env.split(':').any(|p| Path::new(p) == local_bin) {
            let profile = user_home().join(".profile");
            let cur = fs::read_to_string(&profile).unwrap_or_default();
            if !cur.contains("# >>> continuum >>>") {
                let block = format!(
                    "{}\n# >>> continuum >>>\nexport PATH=\"$HOME/.local/bin:$PATH\"\n# <<< continuum <<<\n",
                    cur.trim_end()
                );
                let _ = atomic_write(&profile, &block);
            }
        }
        Ok(format!("symlinks in {}", local_bin.display()))
    }
}

fn unregister_user_path(bin_dir: &Path) {
    #[cfg(windows)]
    {
        let target = bin_dir.to_string_lossy().replace('\'', "''");
        let ps = format!(
            "$t='{0}'; $cur=[Environment]::GetEnvironmentVariable('Path','User'); \
             if($cur){{ $parts=($cur -split ';' | Where-Object {{ $_ -ne '' -and $_.TrimEnd('\\') -ine $t.TrimEnd('\\') }}); \
             [Environment]::SetEnvironmentVariable('Path',($parts -join ';'),'User') }}",
            target
        );
        let mut cmd = headless_command("powershell.exe");
        cmd.args(["-NoProfile", "-Command", &ps]);
        let _ = cmd.output();
    }
    #[cfg(unix)]
    {
        let _ = bin_dir;
        let local_bin = user_home().join(".local").join("bin");
        for name in ["continuum", "ctm"] {
            let p = local_bin.join(name);
            if p.symlink_metadata().is_ok() {
                let _ = fs::remove_file(p);
            }
        }
    }
}

fn run_npm_install(plugin_dir: &Path) -> Result<String, String> {
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let mut cmd = headless_command(npm);
    cmd.current_dir(plugin_dir)
        .args(["install", "--no-audit", "--no-fund"]);
    let out = cmd.output().map_err(|e| format!("npm unavailable: {}", e))?;
    if out.status.success() {
        Ok("installed".to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!("npm install failed: {}", err.lines().next().unwrap_or("unknown error")))
    }
}

fn configure_opencode(oc_dir: &Path, installed_exe: &Path, skip_npm: bool) -> Result<String, String> {
    fs::create_dir_all(oc_dir).map_err(|e| format!("mkdir {}: {}", oc_dir.display(), e))?;
    let cfg_path = oc_dir.join("opencode.json");
    let mut root_map = if let Ok(raw) = fs::read_to_string(&cfg_path) {
        match json::parse(&raw)? {
            Val::Obj(m) => m,
            _ => return Err(format!("{} must contain a JSON object", cfg_path.display())),
        }
    } else {
        let mut m = BTreeMap::new();
        m.insert("$schema".to_string(), jstr("https://opencode.ai/config.json"));
        m
    };

    root_map
        .entry("$schema".to_string())
        .or_insert_with(|| jstr("https://opencode.ai/config.json"));

    let exe_norm = installed_exe.to_string_lossy().replace('\\', "/");

    // Merge mcp.servers.continuum without touching other servers (e.g. fusion360).
    let mcp_entry = root_map
        .entry("mcp".to_string())
        .or_insert_with(|| Val::Obj(BTreeMap::new()));
    if let Val::Obj(ref mut mcp_obj) = mcp_entry {
        let servers = mcp_obj
            .entry("servers".to_string())
            .or_insert_with(|| Val::Obj(BTreeMap::new()));
        if let Val::Obj(ref mut srv_map) = servers {
            srv_map.insert(
                "continuum".to_string(),
                jobj(vec![
                    ("type", jstr("local")),
                    ("command", Val::Arr(vec![jstr(&exe_norm), jstr("mcp-serve")])),
                ]),
            );
        }
    }

    // Set bounded tool_output and compaction defaults only if absent.
    root_map.entry("tool_output".to_string()).or_insert_with(|| {
        jobj(vec![
            ("max_lines", jnum(400.0)),
            ("max_bytes", jnum(24576.0)),
        ])
    });
    root_map.entry("compaction".to_string()).or_insert_with(|| {
        jobj(vec![
            ("auto", jbool(true)),
            ("keep", jobj(vec![("tokens", jnum(6000.0))])),
            ("buffer", jstr("20%")),
        ])
    });

    // Detect if user already configured providers.ferrum.models.qwen4-35b.
    let has_ferrum_qwen4 = root_map
        .get("providers")
        .and_then(|p| p.get("ferrum"))
        .and_then(|f| f.get("models"))
        .and_then(|m| m.get("qwen4-35b"))
        .is_some();

    let agents_entry = root_map
        .entry("agents".to_string())
        .or_insert_with(|| Val::Obj(BTreeMap::new()));
    if let Val::Obj(ref mut agents_map) = agents_entry {
        let existing_model = agents_map
            .get("continuum")
            .and_then(|a| a.get("model"))
            .cloned();
        let mut ag = BTreeMap::new();
        ag.insert("mode".to_string(), jstr("primary"));
        if let Some(m) = existing_model {
            ag.insert("model".to_string(), m);
        } else if has_ferrum_qwen4 {
            ag.insert("model".to_string(), jstr("ferrum/qwen4-35b#high"));
        }
        ag.insert(
            "description".to_string(),
            jstr("Short-context long-horizon project agent backed by Continuum 4-tier non-recursive memory"),
        );
        ag.insert(
            "system".to_string(),
            jstr("You operate under strict bounded context with Continuum (.continuum/). Before editing files, call ctm_scope on target paths to check active ADRs and Dead-Ends. Never repeat a recorded Dead-End. Record architectural decisions, verified facts, and failed attempts immediately with ctm_record. When an output is stubbed as [ev:<id>], retrieve exact lines via ctm_recall instead of re-running expensive commands. Finish each task with ctm_checkpoint."),
        );
        agents_map.insert("continuum".to_string(), Val::Obj(ag));
    }

    atomic_write(&cfg_path, &Val::Obj(root_map).to_json_pretty())?;

    // Write embedded OpenCode v2 plugin.
    let plugin_dir = oc_dir.join("plugins").join("continuum");
    fs::create_dir_all(&plugin_dir)
        .map_err(|e| format!("mkdir {}: {}", plugin_dir.display(), e))?;
    atomic_write(&plugin_dir.join("package.json"), OPENCODE_PLUGIN_PKG)?;
    atomic_write(&plugin_dir.join("index.ts"), OPENCODE_PLUGIN_TS)?;

    let sdk_dir = plugin_dir.join("node_modules").join("@opencode").join("plugin");
    let npm_note = if sdk_dir.exists() {
        "sdk already installed".to_string()
    } else if skip_npm {
        "sdk install skipped".to_string()
    } else {
        match run_npm_install(&plugin_dir) {
            Ok(s) => format!("sdk {}", s),
            Err(e) => format!("sdk pending ({})", e),
        }
    };
    Ok(format!("configured ({}, {})", cfg_path.display(), npm_note))
}

fn remove_opencode(oc_dir: &Path) {
    let cfg_path = oc_dir.join("opencode.json");
    if let Ok(raw) = fs::read_to_string(&cfg_path) {
        if let Ok(Val::Obj(mut root_map)) = json::parse(&raw) {
            if let Some(Val::Obj(ref mut mcp_obj)) = root_map.get_mut("mcp") {
                if let Some(Val::Obj(ref mut srv_map)) = mcp_obj.get_mut("servers") {
                    srv_map.remove("continuum");
                }
            }
            if let Some(Val::Obj(ref mut agents_map)) = root_map.get_mut("agents") {
                agents_map.remove("continuum");
            }
            let _ = atomic_write(&cfg_path, &Val::Obj(root_map).to_json_pretty());
        }
    }
    let plugin_dir = oc_dir.join("plugins").join("continuum");
    if plugin_dir.exists() {
        let _ = fs::remove_dir_all(&plugin_dir);
    }
}

pub fn execute_install(opts: &InstallOptions) -> Result<Val, String> {
    let install_dir = opts.install_dir.clone().unwrap_or_else(default_install_dir);
    let bin_dir = install_dir.join("bin");
    fs::create_dir_all(&bin_dir).map_err(|e| format!("mkdir {}: {}", bin_dir.display(), e))?;

    let src_exe = std::env::current_exe().map_err(|e| format!("current_exe: {}", e))?;
    let dst_exe = bin_dir.join(bin_name());
    let mut installed_files = vec![format!("bin/{}", bin_name())];

    if !same_path(&src_exe, &dst_exe) {
        fs::copy(&src_exe, &dst_exe)
            .map_err(|e| format!("copy {} -> {}: {}", src_exe.display(), dst_exe.display(), e))?;
    }
    set_executable(&dst_exe);

    #[cfg(windows)]
    {
        let ctm_cmd = bin_dir.join("ctm.cmd");
        atomic_write(&ctm_cmd, "@echo off\r\n\"%~dp0continuum.exe\" %*\r\n")?;
        installed_files.push("bin/ctm.cmd".to_string());
    }

    if let Some(ref api) = opts.api_base {
        if !api.trim().is_empty() {
            let defaults = jobj(vec![("ferrum_api_base", jstr(api.trim()))]);
            atomic_write(&install_dir.join("continuum-defaults.json"), &defaults.to_json_pretty())?;
            installed_files.push("continuum-defaults.json".to_string());
        }
    }

    let path_status = if opts.no_path {
        "skipped (--no-path)".to_string()
    } else {
        register_user_path(&bin_dir).unwrap_or_else(|e| format!("skipped ({})", e))
    };

    let oc_dir = opts.opencode_config_dir.clone().unwrap_or_else(default_opencode_config_dir);
    let should_oc = !opts.no_opencode && (opts.with_opencode || oc_dir.exists());
    let oc_status = if should_oc {
        configure_opencode(&oc_dir, &dst_exe, opts.skip_npm)?
    } else if opts.no_opencode {
        "skipped (--no-opencode)".to_string()
    } else {
        format!("skipped ({} not found; pass --with-opencode)", oc_dir.display())
    };

    let manifest = jobj(vec![
        ("version", jstr(VERSION)),
        ("install_dir", jstr(install_dir.to_string_lossy())),
        ("bin_dir", jstr(bin_dir.to_string_lossy())),
        ("executable", jstr(dst_exe.to_string_lossy())),
        ("path_status", jstr(&path_status)),
        ("opencode_integrated", jbool(should_oc)),
        ("opencode_status", jstr(&oc_status)),
        ("installed_at", jstr(iso_now())),
        ("files", Val::Arr(installed_files.into_iter().map(jstr).collect())),
    ]);
    atomic_write(&install_dir.join("install-manifest.json"), &manifest.to_json_pretty())?;

    println!("=== Continuum v{} Installed ===", VERSION);
    println!("  install_dir : {}", install_dir.display());
    println!("  binary      : {}", dst_exe.display());
    println!("  PATH        : {}", path_status);
    println!("  opencode    : {}", oc_status);
    println!();
    println!("Quickstart:");
    println!("  ctm init --workspace . --goal \"Your long-horizon goal\" --profile 16k");
    println!("  ctm doctor");
    println!("  ctm status");
    if should_oc {
        println!("  opencode --agent continuum");
    }
    Ok(manifest)
}

pub fn execute_uninstall(
    install_dir: &Path,
    oc_dir: &Path,
    purge_data: bool,
    no_path: bool,
    remove_oc: bool,
) -> Result<(), String> {
    let bin_dir = install_dir.join("bin");
    if !no_path {
        unregister_user_path(&bin_dir);
    }
    if remove_oc {
        remove_opencode(oc_dir);
    }
    let manifest_p = install_dir.join("install-manifest.json");
    if let Ok(raw) = fs::read_to_string(&manifest_p) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(files) = v.get("files").and_then(|x| x.as_arr()) {
                for f in files {
                    if let Some(rel) = f.as_str() {
                        let p = install_dir.join(rel);
                        if p.is_file() {
                            if let Err(_e) = fs::remove_file(&p) {
                                #[cfg(windows)]
                                {
                                    // Running binary cannot unlink itself on Windows; schedule cleanup.
                                    let _ = headless_command("cmd.exe")
                                        .args(["/C", &format!("ping 127.0.0.1 -n 2 >nul & del /F /Q \"{}\"", p.display())])
                                        .spawn();
                                }
                            }
                        }
                    }
                }
            }
        }
        let _ = fs::remove_file(manifest_p);
    }
    if purge_data {
        let _ = fs::remove_dir_all(install_dir);
    } else {
        let _ = fs::remove_dir(&bin_dir);
    }
    println!(
        "Uninstalled Continuum from {} (remove_opencode={}, purge_data={})",
        install_dir.display(),
        remove_oc,
        purge_data
    );
    Ok(())
}

pub fn run_doctor(store: &ContinuumStore, as_json: bool) -> Result<String, String> {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from(bin_name()));
    let exe_dir = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let path_env = std::env::var("PATH").unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };
    let in_path = path_env
        .split(sep)
        .any(|p| !p.is_empty() && same_path(Path::new(p), &exe_dir));

    let oc_dir = default_opencode_config_dir();
    let oc_cfg_path = oc_dir.join("opencode.json");
    let oc_mcp_ok = fs::read_to_string(&oc_cfg_path)
        .ok()
        .and_then(|s| json::parse(&s).ok())
        .and_then(|v| v.get("mcp")?.get("servers")?.get("continuum").cloned())
        .is_some();
    let oc_plugin_ok = oc_dir.join("plugins").join("continuum").join("index.ts").is_file();
    let oc_sdk_ok = oc_dir
        .join("plugins")
        .join("continuum")
        .join("node_modules")
        .join("@opencode")
        .join("plugin")
        .exists();

    let cfg = store.load_config();
    let ws_init = store.is_initialized();
    let (mcp_bytes, mcp_toks) = tools_list_byte_len();

    let (l0_tok, l0_max, inv_cnt, inv_max, pkt_tok, pkt_max, active_task) = if ws_init {
        let anchor = store.load_anchor()?;
        let board = store.load_tasks();
        let pkt = compile_packet(store)?;
        (
            anchor.l0_tokens(),
            cfg.l0_max_tokens,
            anchor.global_invariants.len(),
            cfg.max_global_invariants,
            pkt.estimated_tokens,
            pkt.budget_tokens,
            board.active_task().map(|t| t.id.clone()),
        )
    } else {
        (0, cfg.l0_max_tokens, 0, cfg.max_global_invariants, 0, cfg.packet_max_tokens, None)
    };

    // Non-fatal 2s health probe on configured Ferrum endpoint.
    let api_base = cfg.ferrum_api_base.trim_end_matches('/');
    let health_base = api_base.strip_suffix("/v1").unwrap_or(api_base);
    let health_url = format!("{}/health", health_base);
    let ferrum_reachable = http_request("GET", &health_url, &[], None, 2)
        .map(|r| r.status < 400)
        .unwrap_or(false);

    if as_json {
        return Ok(jobj(vec![
            ("version", jstr(VERSION)),
            ("executable", jstr(exe.to_string_lossy())),
            ("dir_in_path", jbool(in_path)),
            ("mcp_schema_bytes", jnum(mcp_bytes as f64)),
            ("mcp_schema_tokens", jnum(mcp_toks as f64)),
            ("opencode_dir", jstr(oc_dir.to_string_lossy())),
            ("opencode_mcp_configured", jbool(oc_mcp_ok)),
            ("opencode_plugin_present", jbool(oc_plugin_ok)),
            ("opencode_sdk_installed", jbool(oc_sdk_ok)),
            ("workspace", jstr(store.workspace.to_string_lossy())),
            ("workspace_initialized", jbool(ws_init)),
            ("profile", jstr(&cfg.profile)),
            ("l0_tokens", jnum(l0_tok as f64)),
            ("l0_max_tokens", jnum(l0_max as f64)),
            ("invariants", jnum(inv_cnt as f64)),
            ("max_global_invariants", jnum(inv_max as f64)),
            ("packet_tokens", jnum(pkt_tok as f64)),
            ("packet_budget", jnum(pkt_max as f64)),
            ("active_task", active_task.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("ferrum_health_url", jstr(&health_url)),
            ("ferrum_reachable", jbool(ferrum_reachable)),
        ])
        .to_json_pretty());
    }

    let ok = |b: bool| if b { "OK" } else { "WARN" };
    Ok(format!(
        "Continuum Doctor v{}\n\
         - binary       : {} (dir in PATH: {})\n\
         - mcp schema   : {} bytes (~{} tok, 5 tools)\n\
         - opencode dir : {}\n\
         - opencode MCP : {}\n\
         - opencode plg : {} (SDK installed: {})\n\
         - workspace    : {} (initialized: {})\n\
         - budget       : profile={} | L0={}/{} tok ({}/{} inv) | packet={}/{} tok | active={}\n\
         - ferrum       : {} ({})",
        VERSION,
        exe.display(),
        ok(in_path),
        mcp_bytes,
        mcp_toks,
        oc_dir.display(),
        ok(oc_mcp_ok),
        ok(oc_plugin_ok),
        ok(oc_sdk_ok),
        store.workspace.display(),
        ws_init,
        cfg.profile,
        l0_tok,
        l0_max,
        inv_cnt,
        inv_max,
        pkt_tok,
        pkt_max,
        active_task.as_deref().unwrap_or("none"),
        health_url,
        if ferrum_reachable { "reachable" } else { "unreachable (optional)" },
    ))
}
