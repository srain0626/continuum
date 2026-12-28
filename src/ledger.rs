//! 4-tier Continuum project store under `<workspace>/.continuum/`:
//! - `config.json`: context envelope profile (`16k` | `32k` | `49k`) and hard token budgets
//! - `anchor.json` (`L0`): pinned goal, acceptance criteria, and quota-enforced global invariants
//! - `tasks.json`: milestone & atomic task DAG with `depends_on` and `verify_cmd` gates
//! - `ledger.jsonl` (`L2` + `L3`): append-only event log of decisions, facts, dead-ends, checkpoints
//! - `state_view.json`: materialized active view (superseded entries excluded from packets)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::hash::{estimate_tokens, git_head, hash_file, normalize_rel_path};
use crate::json::{self, append_line, atomic_write, iso_now, jbool, jnum, jobj, jstr, redact_secrets, Val};
use crate::vault::VaultStore;

#[derive(Clone, Debug)]
pub struct ContinuumConfig {
    pub profile: String,
    pub l0_max_tokens: usize,
    pub max_global_invariants: usize,
    pub packet_max_tokens: usize,
    pub keep_recent_tools: usize,
    pub mask_tool_min_chars: usize,
    pub window_tokens: usize,
    pub mask_watermark_tokens: usize,
    pub recompile_watermark_tokens: usize,
    pub ferrum_api_base: String,
    pub ferrum_model: String,
}

impl ContinuumConfig {
    fn default_ferrum_api_base() -> String {
        std::env::var("FERRUM_API_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:8080/v1".to_string())
    }

    pub fn for_profile(profile: &str) -> Self {
        let default_api = Self::default_ferrum_api_base();
        match profile.trim().to_ascii_lowercase().as_str() {
            "32k" => Self {
                profile: "32k".to_string(),
                l0_max_tokens: 800,
                max_global_invariants: 12,
                packet_max_tokens: 1800,
                keep_recent_tools: 6,
                mask_tool_min_chars: 500,
                window_tokens: 32768,
                mask_watermark_tokens: 20500,
                recompile_watermark_tokens: 24500,
                ferrum_api_base: default_api,
                ferrum_model: "qwen4-35b".to_string(),
            },
            "49k" | "48k" => Self {
                profile: "49k".to_string(),
                l0_max_tokens: 800,
                max_global_invariants: 12,
                packet_max_tokens: 2200,
                keep_recent_tools: 8,
                mask_tool_min_chars: 600,
                window_tokens: 49152,
                mask_watermark_tokens: 30000,
                recompile_watermark_tokens: 36000,
                ferrum_api_base: default_api,
                ferrum_model: "qwen4-35b".to_string(),
            },
            _ => Self {
                // Default: tight 16k-safe envelope.
                profile: "16k".to_string(),
                l0_max_tokens: 800,
                max_global_invariants: 12,
                packet_max_tokens: 1400,
                keep_recent_tools: 6,
                mask_tool_min_chars: 500,
                window_tokens: 16384,
                mask_watermark_tokens: 9500,
                recompile_watermark_tokens: 12000,
                ferrum_api_base: default_api,
                ferrum_model: "qwen4-35b".to_string(),
            },
        }
    }

    pub fn to_json(&self) -> Val {
        jobj(vec![
            ("profile", jstr(&self.profile)),
            ("l0_max_tokens", jnum(self.l0_max_tokens as f64)),
            ("max_global_invariants", jnum(self.max_global_invariants as f64)),
            ("packet_max_tokens", jnum(self.packet_max_tokens as f64)),
            ("keep_recent_tools", jnum(self.keep_recent_tools as f64)),
            ("mask_tool_min_chars", jnum(self.mask_tool_min_chars as f64)),
            ("window_tokens", jnum(self.window_tokens as f64)),
            ("mask_watermark_tokens", jnum(self.mask_watermark_tokens as f64)),
            ("recompile_watermark_tokens", jnum(self.recompile_watermark_tokens as f64)),
            ("ferrum_api_base", jstr(&self.ferrum_api_base)),
            ("ferrum_model", jstr(&self.ferrum_model)),
        ])
    }

    pub fn from_json(v: &Val) -> Self {
        let mut c = Self::for_profile(v.get("profile").and_then(|x| x.as_str()).unwrap_or("16k"));
        if let Some(n) = v.get("l0_max_tokens").and_then(|x| x.as_usize()) { c.l0_max_tokens = n.max(200); }
        if let Some(n) = v.get("max_global_invariants").and_then(|x| x.as_usize()) { c.max_global_invariants = n.max(1); }
        if let Some(n) = v.get("packet_max_tokens").and_then(|x| x.as_usize()) { c.packet_max_tokens = n.max(400); }
        if let Some(n) = v.get("keep_recent_tools").and_then(|x| x.as_usize()) { c.keep_recent_tools = n.max(1); }
        if let Some(n) = v.get("mask_tool_min_chars").and_then(|x| x.as_usize()) { c.mask_tool_min_chars = n.max(120); }
        if let Some(n) = v.get("window_tokens").and_then(|x| x.as_usize()) { c.window_tokens = n.max(4096); }
        if let Some(n) = v.get("mask_watermark_tokens").and_then(|x| x.as_usize()) { c.mask_watermark_tokens = n.max(2048); }
        if let Some(n) = v.get("recompile_watermark_tokens").and_then(|x| x.as_usize()) { c.recompile_watermark_tokens = n.max(3072); }
        if let Some(s) = v.get("ferrum_api_base").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() { c.ferrum_api_base = s.trim().to_string(); }
        }
        if let Some(s) = v.get("ferrum_model").and_then(|x| x.as_str()) {
            if !s.trim().is_empty() { c.ferrum_model = s.trim().to_string(); }
        }
        c
    }
}

#[derive(Clone, Debug)]
pub struct InvariantEntry {
    pub id: String,
    pub text: String,
    pub created_at: String,
}

impl InvariantEntry {
    fn to_json(&self) -> Val {
        jobj(vec![
            ("id", jstr(&self.id)),
            ("text", jstr(&self.text)),
            ("created_at", jstr(&self.created_at)),
        ])
    }
    fn from_json(v: &Val) -> Option<Self> {
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            text: v.get("text")?.as_str()?.to_string(),
            created_at: v.get("created_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Anchor {
    pub project_name: String,
    pub goal: String,
    pub acceptance_criteria: Vec<String>,
    pub global_invariants: Vec<InvariantEntry>,
}

impl Anchor {
    pub fn render_l0(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Project: {}\n", self.project_name));
        out.push_str(&format!("Goal: {}\n", self.goal));
        if !self.acceptance_criteria.is_empty() {
            out.push_str("Acceptance:\n");
            for ac in &self.acceptance_criteria {
                out.push_str(&format!("- {}\n", ac));
            }
        }
        if !self.global_invariants.is_empty() {
            out.push_str("Global Invariants:\n");
            for inv in &self.global_invariants {
                out.push_str(&format!("- {}: {}\n", inv.id, inv.text));
            }
        }
        out
    }

    pub fn l0_tokens(&self) -> usize {
        estimate_tokens(&self.render_l0())
    }

    pub fn to_json(&self) -> Val {
        jobj(vec![
            ("project_name", jstr(&self.project_name)),
            ("goal", jstr(&self.goal)),
            (
                "acceptance_criteria",
                Val::Arr(self.acceptance_criteria.iter().map(|s| jstr(s)).collect()),
            ),
            (
                "global_invariants",
                Val::Arr(self.global_invariants.iter().map(|e| e.to_json()).collect()),
            ),
        ])
    }

    pub fn from_json(v: &Val) -> Self {
        let arr_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Self {
            project_name: v.get("project_name").and_then(|x| x.as_str()).unwrap_or("project").to_string(),
            goal: v.get("goal").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            acceptance_criteria: arr_str("acceptance_criteria"),
            global_invariants: v
                .get("global_invariants")
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(InvariantEntry::from_json).collect())
                .unwrap_or_default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TaskNode {
    pub id: String,
    pub milestone: String,
    pub title: String,
    pub contract: String,
    pub scope_paths: Vec<String>,
    pub depends_on: Vec<String>,
    pub verify_cmd: Option<String>,
    pub status: String, // pending | in_progress | blocked | done
    pub last_verify_ev: Option<String>,
    pub summary: Option<String>,
}

impl TaskNode {
    pub fn to_json(&self) -> Val {
        jobj(vec![
            ("id", jstr(&self.id)),
            ("milestone", jstr(&self.milestone)),
            ("title", jstr(&self.title)),
            ("contract", jstr(&self.contract)),
            ("scope_paths", Val::Arr(self.scope_paths.iter().map(|s| jstr(s)).collect())),
            ("depends_on", Val::Arr(self.depends_on.iter().map(|s| jstr(s)).collect())),
            ("verify_cmd", self.verify_cmd.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("status", jstr(&self.status)),
            ("last_verify_ev", self.last_verify_ev.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("summary", self.summary.as_deref().map(jstr).unwrap_or(Val::Null)),
        ])
    }

    pub fn from_json(v: &Val) -> Option<Self> {
        let arr_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            milestone: v.get("milestone").and_then(|x| x.as_str()).unwrap_or("M1").to_string(),
            title: v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            contract: v.get("contract").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            scope_paths: arr_str("scope_paths"),
            depends_on: arr_str("depends_on"),
            verify_cmd: v.get("verify_cmd").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(str::to_string),
            status: v.get("status").and_then(|x| x.as_str()).unwrap_or("pending").to_string(),
            last_verify_ev: v.get("last_verify_ev").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(str::to_string),
            summary: v.get("summary").and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(str::to_string),
        })
    }
}

#[derive(Clone, Debug)]
pub struct TaskBoard {
    pub tasks: Vec<TaskNode>,
    pub active_task_id: Option<String>,
    pub episode_seq: u64,
}

impl TaskBoard {
    pub fn empty() -> Self {
        Self { tasks: Vec::new(), active_task_id: None, episode_seq: 0 }
    }

    pub fn active_task(&self) -> Option<&TaskNode> {
        if let Some(ref id) = self.active_task_id {
            if let Some(t) = self.tasks.iter().find(|t| &t.id == id) {
                return Some(t);
            }
        }
        self.tasks.iter().find(|t| t.status == "in_progress")
    }

    pub fn next_ready_task_id(&self) -> Option<String> {
        let done: BTreeSet<&str> = self
            .tasks
            .iter()
            .filter(|t| t.status == "done")
            .map(|t| t.id.as_str())
            .collect();
        self.tasks
            .iter()
            .find(|t| {
                t.status == "pending"
                    && t.depends_on.iter().all(|d| done.contains(d.as_str()))
            })
            .map(|t| t.id.clone())
    }

    pub fn to_json(&self) -> Val {
        jobj(vec![
            ("tasks", Val::Arr(self.tasks.iter().map(|t| t.to_json()).collect())),
            ("active_task_id", self.active_task_id.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("episode_seq", jnum(self.episode_seq as f64)),
        ])
    }

    pub fn from_json(v: &Val) -> Self {
        Self {
            tasks: v
                .get("tasks")
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(TaskNode::from_json).collect())
                .unwrap_or_default(),
            active_task_id: v
                .get("active_task_id")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            episode_seq: v.get("episode_seq").and_then(|x| x.as_u64()).unwrap_or(0),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LedgerRecord {
    pub id: String,
    pub kind: String, // decision | fact | dead_end | checkpoint
    pub status: String, // active | superseded
    pub supersedes: Option<String>,
    pub scope_paths: Vec<String>,
    pub text: String,
    pub why: String,
    pub next_action: String,
    pub task_id: Option<String>,
    pub ev_id: Option<String>,
    pub verify_cmd: Option<String>,
    pub verify_ok: Option<bool>,
    pub touched_files: Vec<String>,
    pub file_hashes: BTreeMap<String, String>,
    pub git_head: Option<String>,
    pub episode_id: String,
    pub created_at: String,
}

impl LedgerRecord {
    pub fn to_json(&self) -> Val {
        let hashes = Val::Obj(
            self.file_hashes
                .iter()
                .map(|(k, v)| (k.clone(), jstr(v)))
                .collect(),
        );
        jobj(vec![
            ("id", jstr(&self.id)),
            ("kind", jstr(&self.kind)),
            ("status", jstr(&self.status)),
            ("supersedes", self.supersedes.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("scope_paths", Val::Arr(self.scope_paths.iter().map(|s| jstr(s)).collect())),
            ("text", jstr(&self.text)),
            ("why", jstr(&self.why)),
            ("next_action", jstr(&self.next_action)),
            ("task_id", self.task_id.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("ev_id", self.ev_id.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("verify_cmd", self.verify_cmd.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("verify_ok", self.verify_ok.map(jbool).unwrap_or(Val::Null)),
            ("touched_files", Val::Arr(self.touched_files.iter().map(|s| jstr(s)).collect())),
            ("file_hashes", hashes),
            ("git_head", self.git_head.as_deref().map(jstr).unwrap_or(Val::Null)),
            ("episode_id", jstr(&self.episode_id)),
            ("created_at", jstr(&self.created_at)),
        ])
    }

    pub fn from_json(v: &Val) -> Option<Self> {
        let arr_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_arr())
                .map(|a| a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let opt_str = |k: &str| {
            v.get(k)
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let mut file_hashes = BTreeMap::new();
        if let Some(m) = v.get("file_hashes").and_then(|x| x.as_obj()) {
            for (k, hv) in m {
                if let Some(s) = hv.as_str() {
                    file_hashes.insert(k.clone(), s.to_string());
                }
            }
        }
        Some(Self {
            id: v.get("id")?.as_str()?.to_string(),
            kind: v.get("kind")?.as_str()?.to_string(),
            status: v.get("status").and_then(|x| x.as_str()).unwrap_or("active").to_string(),
            supersedes: opt_str("supersedes"),
            scope_paths: arr_str("scope_paths"),
            text: v.get("text").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            why: v.get("why").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            next_action: v.get("next_action").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            task_id: opt_str("task_id"),
            ev_id: opt_str("ev_id"),
            verify_cmd: opt_str("verify_cmd"),
            verify_ok: v.get("verify_ok").and_then(|x| x.as_bool()),
            touched_files: arr_str("touched_files"),
            file_hashes,
            git_head: opt_str("git_head"),
            episode_id: v.get("episode_id").and_then(|x| x.as_str()).unwrap_or("ep-0000").to_string(),
            created_at: v.get("created_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        })
    }
}

#[derive(Clone, Debug)]
pub struct StalenessInfo {
    pub is_stale: bool,
    pub changed_files: Vec<String>,
}

impl StalenessInfo {
    pub fn tag(&self) -> String {
        if !self.is_stale {
            String::new()
        } else {
            format!(" [STALE: {} modified since record — re-verify]", self.changed_files.join(", "))
        }
    }
}

pub fn check_staleness(workspace: &Path, rec: &LedgerRecord) -> StalenessInfo {
    if rec.file_hashes.is_empty() || !matches!(rec.kind.as_str(), "fact" | "decision") {
        return StalenessInfo { is_stale: false, changed_files: Vec::new() };
    }
    let mut changed = Vec::new();
    for (rel, old_hash) in &rec.file_hashes {
        let full = workspace.join(rel);
        match hash_file(&full) {
            Some(cur) if cur == *old_hash => {}
            _ => changed.push(rel.clone()),
        }
    }
    StalenessInfo { is_stale: !changed.is_empty(), changed_files: changed }
}

pub struct ContinuumStore {
    pub workspace: PathBuf,
    pub state_dir: PathBuf,
    pub vault: VaultStore,
}

impl ContinuumStore {
    pub fn new(workspace: impl AsRef<Path>) -> Self {
        let ws = workspace.as_ref().to_path_buf();
        let state_dir = ws.join(".continuum");
        let vault = VaultStore::new(&state_dir);
        Self { workspace: ws, state_dir, vault }
    }

    pub fn is_initialized(&self) -> bool {
        self.state_dir.join("anchor.json").exists()
    }

    pub fn config_path(&self) -> PathBuf { self.state_dir.join("config.json") }
    pub fn anchor_path(&self) -> PathBuf { self.state_dir.join("anchor.json") }
    pub fn tasks_path(&self) -> PathBuf { self.state_dir.join("tasks.json") }
    pub fn ledger_path(&self) -> PathBuf { self.state_dir.join("ledger.jsonl") }
    pub fn state_view_path(&self) -> PathBuf { self.state_dir.join("state_view.json") }
    pub fn packet_path(&self) -> PathBuf { self.state_dir.join("packet.current.md") }
    pub fn episodes_dir(&self) -> PathBuf { self.state_dir.join("episodes") }

    pub fn init(&self, goal: &str, profile: &str, project_name: Option<&str>) -> Result<(), String> {
        fs::create_dir_all(self.episodes_dir()).map_err(|e| format!("mkdir episodes: {}", e))?;
        fs::create_dir_all(&self.vault.dir).map_err(|e| format!("mkdir vault: {}", e))?;

        let cfg = ContinuumConfig::for_profile(profile);
        if !self.config_path().exists() || !profile.is_empty() {
            atomic_write(&self.config_path(), &cfg.to_json().to_json_pretty())?;
        }
        let pname = project_name
            .map(str::to_string)
            .or_else(|| self.workspace.file_name().and_then(|n| n.to_str()).map(str::to_string))
            .unwrap_or_else(|| "project".to_string());

        let mut anchor = self.load_anchor().unwrap_or(Anchor {
            project_name: pname,
            goal: goal.to_string(),
            acceptance_criteria: Vec::new(),
            global_invariants: Vec::new(),
        });
        if !goal.trim().is_empty() {
            anchor.goal = redact_secrets(goal.trim());
        }
        self.save_anchor(&anchor, &cfg)?;

        if !self.tasks_path().exists() {
            self.save_tasks(&TaskBoard::empty())?;
        }
        if !self.ledger_path().exists() {
            atomic_write(&self.ledger_path(), "")?;
        }
        let _ = self.materialize_view()?;
        Ok(())
    }

    pub fn ensure_initialized(&self) -> Result<(), String> {
        if !self.is_initialized() {
            self.init("Long-horizon bounded-context project", "16k", None)?;
        }
        Ok(())
    }

    pub fn load_config(&self) -> ContinuumConfig {
        fs::read_to_string(self.config_path())
            .ok()
            .and_then(|s| json::parse(&s).ok())
            .map(|v| ContinuumConfig::from_json(&v))
            .unwrap_or_else(|| ContinuumConfig::for_profile("16k"))
    }

    pub fn load_anchor(&self) -> Result<Anchor, String> {
        let raw = fs::read_to_string(self.anchor_path())
            .map_err(|_| "Continuum not initialized (.continuum/anchor.json missing)".to_string())?;
        let v = json::parse(&raw)?;
        Ok(Anchor::from_json(&v))
    }

    pub fn save_anchor(&self, anchor: &Anchor, cfg: &ContinuumConfig) -> Result<(), String> {
        if anchor.global_invariants.len() > cfg.max_global_invariants {
            let ids: Vec<&str> = anchor.global_invariants.iter().map(|i| i.id.as_str()).collect();
            return Err(format!(
                "L0 invariant quota exceeded ({}/{}). Pass supersedes=<id> to replace one of [{}], or pass scope=[\"path/...\"] to store in L2 (0 L0 tokens).",
                anchor.global_invariants.len(),
                cfg.max_global_invariants,
                ids.join(", ")
            ));
        }
        let toks = anchor.l0_tokens();
        if toks > cfg.l0_max_tokens {
            let ids: Vec<&str> = anchor.global_invariants.iter().map(|i| i.id.as_str()).collect();
            return Err(format!(
                "L0 token ceiling exceeded ({} > {} tok). Shorten text, pass supersedes=<id> to replace one of [{}], or pass scope=[\"path/...\"] to demote to L2 (0 L0 tokens).",
                toks,
                cfg.l0_max_tokens,
                ids.join(", ")
            ));
        }
        atomic_write(&self.anchor_path(), &anchor.to_json().to_json_pretty())
    }

    pub fn add_or_replace_invariant(
        &self,
        text: &str,
        supersedes: Option<&str>,
    ) -> Result<InvariantEntry, String> {
        self.ensure_initialized()?;
        let cfg = self.load_config();
        let mut anchor = self.load_anchor()?;
        let clean = redact_secrets(text.trim());
        if clean.is_empty() {
            return Err("invariant text must not be empty".to_string());
        }
        if let Some(old_id) = supersedes.map(str::trim).filter(|s| !s.is_empty()) {
            let Some(pos) = anchor.global_invariants.iter().position(|i| i.id == old_id) else {
                return Err(format!("invariant '{}' not found in L0 anchor", old_id));
            };
            let entry = InvariantEntry {
                id: old_id.to_string(),
                text: clean,
                created_at: iso_now(),
            };
            anchor.global_invariants[pos] = entry.clone();
            self.save_anchor(&anchor, &cfg)?;
            return Ok(entry);
        }
        let max_num = anchor
            .global_invariants
            .iter()
            .filter_map(|i| i.id.strip_prefix("INV-")?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let entry = InvariantEntry {
            id: format!("INV-{:03}", max_num + 1),
            text: clean,
            created_at: iso_now(),
        };
        anchor.global_invariants.push(entry.clone());
        self.save_anchor(&anchor, &cfg)?;
        Ok(entry)
    }

    pub fn load_tasks(&self) -> TaskBoard {
        fs::read_to_string(self.tasks_path())
            .ok()
            .and_then(|s| json::parse(&s).ok())
            .map(|v| TaskBoard::from_json(&v))
            .unwrap_or_else(TaskBoard::empty)
    }

    pub fn save_tasks(&self, board: &TaskBoard) -> Result<(), String> {
        atomic_write(&self.tasks_path(), &board.to_json().to_json_pretty())
    }

    pub fn current_episode_id(&self) -> String {
        let board = self.load_tasks();
        format!("ep-{:04}", board.episode_seq + 1)
    }

    pub fn bump_episode_seq(&self) -> Result<String, String> {
        let mut board = self.load_tasks();
        board.episode_seq += 1;
        let id = format!("ep-{:04}", board.episode_seq);
        self.save_tasks(&board)?;
        Ok(id)
    }

    pub fn capture_file_hashes(&self, scope_paths: &[String]) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for raw in scope_paths {
            let norm = normalize_rel_path(raw);
            if norm.is_empty() || norm == "*" || norm.contains('*') {
                continue;
            }
            let full = self.workspace.join(&norm);
            if full.is_file() {
                if let Some(h) = hash_file(&full) {
                    out.insert(norm, h);
                }
            }
        }
        out
    }

    pub fn load_all_records(&self) -> Vec<LedgerRecord> {
        let Ok(raw) = fs::read_to_string(self.ledger_path()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in raw.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(v) = json::parse(t) {
                if let Some(rec) = LedgerRecord::from_json(&v) {
                    out.push(rec);
                }
            }
        }
        out
    }

    pub fn materialize_view(&self) -> Result<Vec<LedgerRecord>, String> {
        let mut records = self.load_all_records();
        let mut superseded_ids: BTreeSet<String> = BTreeSet::new();
        for r in &records {
            if let Some(ref old) = r.supersedes {
                superseded_ids.insert(old.clone());
            }
        }
        for r in &mut records {
            if superseded_ids.contains(&r.id) {
                r.status = "superseded".to_string();
            } else {
                r.status = "active".to_string();
            }
        }
        let active: Vec<&LedgerRecord> = records.iter().filter(|r| r.status == "active").collect();
        let view = jobj(vec![
            ("updated_at", jstr(iso_now())),
            ("total_records", jnum(records.len() as f64)),
            ("active_count", jnum(active.len() as f64)),
            ("records", Val::Arr(active.iter().map(|r| r.to_json()).collect())),
        ]);
        atomic_write(&self.state_view_path(), &view.to_json_pretty())?;
        Ok(records)
    }

    pub fn load_active_records(&self) -> Vec<LedgerRecord> {
        if let Ok(raw) = fs::read_to_string(self.state_view_path()) {
            if let Ok(v) = json::parse(&raw) {
                if let Some(arr) = v.get("records").and_then(|x| x.as_arr()) {
                    return arr.iter().filter_map(LedgerRecord::from_json).collect();
                }
            }
        }
        self.load_all_records()
            .into_iter()
            .filter(|r| r.status == "active")
            .collect()
    }

    fn next_record_id(&self, kind: &str) -> String {
        let prefix = match kind {
            "decision" => "ADR",
            "fact" => "FACT",
            "dead_end" => "DE",
            "checkpoint" => "CP",
            _ => "REC",
        };
        let pat = format!("{}-", prefix);
        let max_num = self
            .load_all_records()
            .iter()
            .filter_map(|r| r.id.strip_prefix(&pat)?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        format!("{}-{:04}", prefix, max_num + 1)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn append_record(
        &self,
        kind: &str,
        text: &str,
        why: &str,
        scope_paths: Vec<String>,
        supersedes: Option<String>,
        ev_id: Option<String>,
        task_id: Option<String>,
        next_action: &str,
        verify_cmd: Option<String>,
        verify_ok: Option<bool>,
        touched_files: Vec<String>,
    ) -> Result<LedgerRecord, String> {
        self.ensure_initialized()?;
        let norm_scopes: Vec<String> = scope_paths
            .into_iter()
            .map(|p| normalize_rel_path(&p))
            .filter(|p| !p.is_empty())
            .collect();
        let file_hashes = if matches!(kind, "decision" | "fact") {
            self.capture_file_hashes(&norm_scopes)
        } else {
            BTreeMap::new()
        };
        let rec = LedgerRecord {
            id: self.next_record_id(kind),
            kind: kind.to_string(),
            status: "active".to_string(),
            supersedes: supersedes.filter(|s| !s.trim().is_empty()),
            scope_paths: norm_scopes,
            text: redact_secrets(text.trim()),
            why: redact_secrets(why.trim()),
            next_action: redact_secrets(next_action.trim()),
            task_id,
            ev_id,
            verify_cmd,
            verify_ok,
            touched_files,
            file_hashes,
            git_head: git_head(&self.workspace),
            episode_id: self.current_episode_id(),
            created_at: iso_now(),
        };
        append_line(&self.ledger_path(), &rec.to_json().to_json())?;
        let _ = self.materialize_view()?;
        Ok(rec)
    }

    pub fn add_or_update_task(
        &self,
        task_id: Option<&str>,
        milestone: &str,
        title: &str,
        contract: &str,
        scope_paths: Vec<String>,
        depends_on: Vec<String>,
        verify_cmd: Option<String>,
    ) -> Result<TaskNode, String> {
        self.ensure_initialized()?;
        let mut board = self.load_tasks();
        let id = match task_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => {
                let max_n = board
                    .tasks
                    .iter()
                    .filter_map(|t| t.id.strip_prefix('T')?.parse::<u64>().ok())
                    .max()
                    .unwrap_or(0);
                format!("T{}", max_n + 1)
            }
        };
        let norm_scopes: Vec<String> = scope_paths
            .into_iter()
            .map(|p| normalize_rel_path(&p))
            .filter(|p| !p.is_empty())
            .collect();
        let node = TaskNode {
            id: id.clone(),
            milestone: if milestone.trim().is_empty() { "M1".to_string() } else { milestone.trim().to_string() },
            title: title.trim().to_string(),
            contract: contract.trim().to_string(),
            scope_paths: norm_scopes,
            depends_on,
            verify_cmd: verify_cmd.filter(|s| !s.trim().is_empty()),
            status: "pending".to_string(),
            last_verify_ev: None,
            summary: None,
        };
        if let Some(pos) = board.tasks.iter().position(|t| t.id == id) {
            let mut updated = node.clone();
            updated.status = board.tasks[pos].status.clone();
            updated.last_verify_ev = board.tasks[pos].last_verify_ev.clone();
            updated.summary = board.tasks[pos].summary.clone();
            board.tasks[pos] = updated.clone();
            self.save_tasks(&board)?;
            return Ok(updated);
        }
        board.tasks.push(node.clone());
        if board.active_task_id.is_none() {
            if let Some(rid) = board.next_ready_task_id() {
                if let Some(t) = board.tasks.iter_mut().find(|t| t.id == rid) {
                    t.status = "in_progress".to_string();
                }
                board.active_task_id = Some(rid);
            }
        }
        self.save_tasks(&board)?;
        Ok(node)
    }

    pub fn activate_task(&self, task_id: &str) -> Result<TaskNode, String> {
        let mut board = self.load_tasks();
        let Some(pos) = board.tasks.iter().position(|t| t.id == task_id) else {
            return Err(format!("task '{}' not found", task_id));
        };
        if board.tasks[pos].status != "done" {
            board.tasks[pos].status = "in_progress".to_string();
        }
        let chosen = board.tasks[pos].clone();
        board.active_task_id = Some(chosen.id.clone());
        self.save_tasks(&board)?;
        Ok(chosen)
    }
}
