# Continuum

**English** · [한국어](README.ko.md)

[![Rust std only](https://img.shields.io/badge/Rust-0_external_crates-0f172a?style=flat-square)](Cargo.toml)
[![Binary size](https://img.shields.io/badge/binary-%3C_1_MB-16a34a?style=flat-square)](#)
[![MCP budget](https://img.shields.io/badge/MCP-5_tools_%3C_550_tok-0ea5e9?style=flat-square)](#)
[![License: MIT](https://img.shields.io/badge/license-MIT-16a34a?style=flat-square)](LICENSE)

Zero-dependency Rust memory engine, non-recursive Depth-1 context compiler, ultra-lean 5-tool MCP server, and clean-room autonomous episode runner designed for **long-horizon projects on short-context (`16K–49K`) LLMs** (local OpenAI-compatible backends such as [Ferrum](https://github.com/srain0626/ferrum), llama.cpp, vLLM, or OpenCode v2).

---

## Why Continuum?

| Failure Mode | What Continuum Does |
| :--- | :--- |
| **Over-compression loses long-term memory** | Large tool outputs are stored verbatim in a content-addressable **Evidence Vault** (`.continuum/vault/<sha256>.txt`) and replaced by 1-line handles (`[ev:<id> ... — recall with ctm_recall]`). Failed approaches are tracked as first-class **Dead-Ends**, and `decision`/`fact` records carry SHA-256 file hashes for automatic `[STALE: ...]` tagging when code changes. |
| **Repeated compaction degrades context quality** | **Zero summary-of-summary.** On compaction or episode end, raw messages are archived to `.continuum/episodes/ep-XXXX.jsonl` (WAL), and `.continuum/packet.current.md` is deterministically recompiled at **Depth-1** strictly from canonical state (`anchor.json` + `tasks.json` + materialized active `state_view.json`). |
| **Bloated base context stalls work** | Tight `16k` default envelope (`L0 Anchor <= 800 tok`, max `12` global invariants, packet `<= 1,400 tok`). Exceeding quota rejects global writes and prompts `supersedes` or path-scoped L2 demotion (`0 L0 tok`). MCP exposes exactly 5 tools (`tools/list` JSON **`< 2,200 B`**). |

---

## One-Command Install

### Windows (PowerShell 5.1+)
```powershell
irm https://raw.githubusercontent.com/srain0626/continuum/main/install.ps1 | iex
```

### Linux / macOS
```sh
curl -fsSL https://raw.githubusercontent.com/srain0626/continuum/main/install.sh | sh
```

### From a Local Clone
```powershell
git clone https://github.com/srain0626/continuum.git
cd continuum
.\install.ps1        # Windows
# ./install.sh       # Linux / macOS
```

What `install` does automatically:
- Installs the single `< 1 MB` `continuum` binary (+ `ctm` short alias) to `%LOCALAPPDATA%\Continuum\bin` (Windows) or `~/.local/share/continuum/bin` + `~/.local/bin` symlinks (Linux/macOS) and registers it on your user `PATH`.
- If OpenCode v2 config (`~/.config/opencode`) exists (or `--with-opencode` is passed), non-destructively merges `mcp.servers.continuum`, bounded `tool_output`/`compaction` defaults, the `continuum` agent profile, and writes the embedded `@opencode/plugin` v2 plugin to `~/.config/opencode/plugins/continuum/`.

Useful installer flags: `--no-path`, `--no-opencode`, `--with-opencode`, `--install-dir DIR`, `--api-base URL`.

---

## 30-Second Quickstart

```powershell
# 1. Initialize project state (.continuum/)
ctm init --workspace . --goal "Your long-horizon goal" --profile 16k

# 2. Check installation, OpenCode integration, MCP budget, and backend health
ctm doctor

# 3. Record L0 invariants, L2 scoped decisions, dead-ends, and tasks
ctm record --kind invariant --text "Zero external crates in core"
ctm record --kind decision --scope src/server.rs --text "Keep HTTP/1.1 keep-alive" --why "Lower latency"
ctm record --kind dead_end --scope src/server.rs --text "Raw UDP framing dropped packets" --why "Loopback loss"
ctm record --kind task --task-id T1 --title "Implement parser" --scope src/parser.rs --verify-cmd "cargo test" --text "RFC parser"

# 4. Inspect budget, scope warnings, or recall verbatim vaulted evidence
ctm status
ctm scope src/server.rs
ctm recall --ev <12-char-id> --lines 120..150

# 5. Checkpoint with verification gate (blocks `done` if verify_cmd fails)
ctm checkpoint --task-id T1 --summary "Parser implemented" --done

# 6. Run autonomous clean-room episodes (defaults to FERRUM_API_BASE or http://127.0.0.1:8080/v1)
ctm run --workspace . --worker ferrum --api-base http://127.0.0.1:8080/v1 --model qwen4-35b
# Or drive OpenCode headless per task episode:
ctm run --workspace . --worker opencode
```

### OpenCode v2 Usage
```powershell
opencode --agent continuum
```

---

## Context Budget Profiles

| Profile | Window | L0 Cap | Packet Cap | Vault Mask Watermark | Recompile Watermark |
| :--- | ---: | ---: | ---: | ---: | ---: |
| `16k` (default) | `16,384` | `800 tok` | `1,400 tok` | `9,500 tok` | `12,000 tok` |
| `32k` | `32,768` | `800 tok` | `1,800 tok` | `20,500 tok` | `24,500 tok` |
| `49k` | `49,152` | `800 tok` | `2,200 tok` | `30,000 tok` | `36,000 tok` |

## 5-Tool MCP Surface (`continuum mcp-serve`)
1. `ctm_status` — view budget/cursor/packet or init/activate a task
2. `ctm_record` — append invariant (L0 quota-checked), decision, fact, dead_end, or task
3. `ctm_scope` — fetch active dead-ends, ADRs, and facts (`[STALE]` checked) for target paths
4. `ctm_recall` — lossless line-range/pattern Vault recall or hybrid BM25 + 3-gram search
5. `ctm_checkpoint` — run `verify_cmd` gate, advance task DAG, recompile Depth-1 packet

## Uninstall
```powershell
continuum uninstall --remove-opencode    # keep .continuum/ project data intact
```

## Build & Test
```powershell
cargo test
cargo build --release
```

## License
[MIT](LICENSE)
