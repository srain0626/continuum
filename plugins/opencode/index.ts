import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { Plugin } from "@opencode/plugin";

const KEEP_RECENT_TOOLS = 6;
const MASK_MIN_CHARS = 500;

const DROP_FOR_SHORT_CTX = new Set([
  "websearch",
  "webfetch",
  "codesearch",
  "lsp",
  "notebook",
  "notebookedit",
  "notebookread",
  "browser",
  "todowrite",
  "todoread",
  "skill",
  "batch",
  "plan_enter",
  "plan_exit",
]);

function continuumBin(): string {
  const env = process.env.CONTINUUM_BIN?.trim();
  if (env && existsSync(env)) return env;

  const exe = process.platform === "win32" ? "continuum.exe" : "continuum";
  const candidates: string[] = [];
  if (process.platform === "win32" && process.env.LOCALAPPDATA) {
    candidates.push(join(process.env.LOCALAPPDATA, "Continuum", "bin", exe));
  }
  candidates.push(join(homedir(), ".local", "bin", exe));
  candidates.push(join(homedir(), ".local", "share", "continuum", "bin", exe));
  for (const c of candidates) {
    if (existsSync(c)) return c;
  }
  return "continuum";
}

function hasContinuum(dir: string): boolean {
  try {
    return existsSync(join(dir, ".continuum", "anchor.json"));
  } catch {
    return false;
  }
}

function runContinuum(args: string[], input?: string, timeoutMs = 15_000): string | null {
  const bin = continuumBin();
  const res = spawnSync(bin, args, {
    input,
    encoding: "utf8",
    timeout: timeoutMs,
    maxBuffer: 16 * 1024 * 1024,
    windowsHide: true,
  });
  if (res.error || res.status !== 0 || !res.stdout) return null;
  return res.stdout.trim();
}

function loadPacket(dir: string): string | null {
  const out = runContinuum(["compile", "--workspace", dir]);
  if (out) return out;
  try {
    const p = join(dir, ".continuum", "packet.current.md");
    if (existsSync(p)) return readFileSync(p, "utf8");
  } catch {
    // ignore read errors
  }
  return null;
}

function extractResultText(result: unknown): string | null {
  if (typeof result === "string") return result;
  if (!result || typeof result !== "object") return null;
  const r = result as { type?: string; value?: unknown };
  if (r.type === "text" || r.type === "error") {
    return typeof r.value === "string" ? r.value : JSON.stringify(r.value ?? "");
  }
  if (r.type === "json") {
    return typeof r.value === "string" ? r.value : JSON.stringify(r.value ?? "");
  }
  if (r.type === "content" && Array.isArray(r.value)) {
    const texts: string[] = [];
    for (const item of r.value) {
      if (item && typeof item === "object" && (item as { type?: string }).type === "text") {
        const t = (item as { text?: unknown }).text;
        if (typeof t === "string") texts.push(t);
      }
    }
    return texts.length > 0 ? texts.join("\n") : null;
  }
  return null;
}

function vaultPut(dir: string, source: string, content: string): string | null {
  const raw = runContinuum(["vault-put", "--workspace", dir, "--source", source], content);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as { stub?: string };
    return typeof parsed.stub === "string" ? parsed.stub : null;
  } catch {
    return null;
  }
}

function normalizeMessagesForIngest(messages: ReadonlyArray<unknown>): Array<Record<string, unknown>> {
  const out: Array<Record<string, unknown>> = [];
  for (const m of messages) {
    if (!m || typeof m !== "object") continue;
    const msg = m as { role?: string; content?: unknown };
    const role = typeof msg.role === "string" ? msg.role : "user";
    if (typeof msg.content === "string") {
      out.push({ role, content: msg.content });
      continue;
    }
    if (Array.isArray(msg.content)) {
      const texts: string[] = [];
      for (const part of msg.content) {
        if (!part || typeof part !== "object") continue;
        const p = part as { type?: string; text?: string; name?: string; id?: string; result?: unknown };
        if (p.type === "text" && typeof p.text === "string") {
          texts.push(p.text);
        } else if (p.type === "tool-result") {
          const rtxt = extractResultText(p.result);
          if (rtxt) {
            out.push({
              role: "tool",
              tool_call_id: p.id ?? p.name ?? "tool",
              content: rtxt,
            });
          }
        }
      }
      if (texts.length > 0) {
        out.push({ role, content: texts.join("\n") });
      }
    }
  }
  return out;
}

function pruneOldToolResultsInPlace(dir: string, messages: Array<unknown>): void {
  type Slot = {
    source: string;
    text: string;
    apply: (stub: string) => void;
  };
  const slots: Slot[] = [];
  for (const m of messages) {
    if (!m || typeof m !== "object") continue;
    const msg = m as { role?: string; content?: unknown };
    if (typeof msg.content === "string" && msg.role === "tool") {
      const txt = msg.content;
      slots.push({
        source: "tool",
        text: txt,
        apply: (stub) => {
          msg.content = stub;
        },
      });
      continue;
    }
    if (!Array.isArray(msg.content)) continue;
    for (const part of msg.content) {
      if (!part || typeof part !== "object") continue;
      const p = part as { type?: string; name?: string; result?: { type?: string; value?: unknown } };
      if (p.type !== "tool-result" || !p.result) continue;
      const tname = typeof p.name === "string" ? p.name : "tool";
      if (tname.includes("ctm_")) continue;
      const txt = extractResultText(p.result);
      if (!txt) continue;
      slots.push({
        source: tname,
        text: txt,
        apply: (stub) => {
          p.result = { type: "text", value: stub };
        },
      });
    }
  }
  if (slots.length <= KEEP_RECENT_TOOLS) return;
  const cutoff = slots.length - KEEP_RECENT_TOOLS;
  for (let i = 0; i < cutoff; i++) {
    const s = slots[i];
    if (s.text.length < MASK_MIN_CHARS || s.text.startsWith("[ev:")) continue;
    const stub = vaultPut(dir, s.source, s.text);
    if (stub) s.apply(stub);
  }
}

export default Plugin.define({
  id: "continuum",
  async setup(ctx) {
    const dir = ctx.location.directory;
    const sessionPackets = new Map<string, string>();

    await ctx.session.hook("context", async (event) => {
      const isFerrum = event.model?.providerID === "ferrum";
      const isContinuumAgent = event.agent === "continuum";

      // 1. Deterministic turn-0 tool-bloat pruning for short-context local runs.
      // Always removes the exact same set so KV prefix caches stay intact.
      if (isFerrum || isContinuumAgent) {
        for (const toolName of Object.keys(event.tools)) {
          const low = toolName.toLowerCase();
          if (low.includes("ctm_")) continue;
          if (
            DROP_FOR_SHORT_CTX.has(low) ||
            low.startsWith("opencode_console") ||
            (isContinuumAgent && low.startsWith("fusion360"))
          ) {
            delete event.tools[toolName];
          }
        }
      }

      // 2. Active Continuum workspace integration: frozen Depth-1 packet + lossless Vault stubbing.
      if (!hasContinuum(dir)) return;

      let pkt = sessionPackets.get(event.sessionID);
      if (!pkt) {
        pkt = loadPacket(dir) ?? undefined;
        if (pkt) sessionPackets.set(event.sessionID, pkt);
      }
      if (pkt) {
        const alreadyInjected = event.system.some((s) => s.text.includes("## [L0 Anchor"));
        if (!alreadyInjected) {
          event.system.push({
            type: "text",
            text: `\n# Continuum Canonical Project State\n${pkt}`,
          });
        }
      }

      pruneOldToolResultsInPlace(dir, event.messages);
    });

    await ctx.session.hook("compaction", async (event) => {
      const isFerrum = event.model?.providerID === "ferrum";
      const isContinuumAgent = event.agent === "continuum";
      if (!hasContinuum(dir) && !isContinuumAgent && !isFerrum) return;

      const normalized = normalizeMessagesForIngest(event.messages);
      const payload = JSON.stringify({ messages: normalized });
      const raw = runContinuum(
        ["ingest-transcript", "--workspace", dir, "--reason", "opencode-compaction"],
        payload,
        20_000,
      );
      if (!raw) return;

      try {
        const parsed = JSON.parse(raw) as { summary?: string };
        if (typeof parsed.summary === "string" && parsed.summary.trim().length > 0) {
          sessionPackets.set(event.sessionID, parsed.summary);
          event.result = {
            summary: `[Continuum Non-Recursive Depth-1 State]\n${parsed.summary}`,
          };
        }
      } catch {
        // Fallback silently to OpenCode compaction if output is unexpected.
      }
    });
  },
});
