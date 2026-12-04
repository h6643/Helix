// 从 agent-flow-panel.tsx 抽出的纯工具函数 / 类型。
// 这里只放无 React 依赖、无组件状态的逻辑，主文件与子组件按需 import。

import { isElectron, electronHelix } from "@/lib/electron-bridge";
import { generateId } from "@/lib/format";
import {
  blobToDataUrl,
  compressImage,
} from "@/lib/image-utils";
import {
  ensureSessionMapLoaded,
  persistSessionMapEntries,
  type SessionMapEntry,
} from "@/lib/session-map";
import { isRemoteWorkDir } from "@/lib/remote-projects";
import type {
  ChatMessage,
  PendingChange,
  ExecutionStep,
  StreamingResponseBlock,
  FileAttachment,
  LinkAttachment,
} from "@/stores/helix-types";
import type { ReasoningEffortLevel } from "@/stores/helix-types";

// ── Persisted session map helpers ────────────────────────────────────────

export async function persistSessionMap(
  map: Map<string, SessionMapEntry>,
): Promise<void> {
  try {
    await persistSessionMapEntries(map);
  } catch {
    /* best-effort persistence — never block the UI on it */
  }
}

export async function lookupSessionSidsForConversation(
  cid: string,
): Promise<string[]> {
  if (!isElectron() || !cid) return [];
  try {
    const r = (await electronHelix.send("session/index_lookup_conversation", {
      conversation_id: cid,
    })) as { session_ids?: unknown };
    const sids: unknown[] = Array.isArray(r?.session_ids) ? r.session_ids : [];
    return sids.filter((s): s is string => typeof s === "string" && !!s.trim());
  } catch {
    return [];
  }
}

export async function awaitSessionMap(ref: {
  current: Map<string, SessionMapEntry>;
}): Promise<Map<string, SessionMapEntry>> {
  const loaded = await ensureSessionMapLoaded();
  if (ref.current.size === 0 && loaded.size > 0) {
    ref.current = loaded;
  }
  return ref.current;
}

export function rebindSessionSid(
  map: Map<string, SessionMapEntry>,
  cid: string,
  next: Omit<SessionMapEntry, "sids">,
) {
  const prev = map.get(cid);
  const sids = new Set([
    ...(prev?.sids || []),
    ...(prev ? [prev.sid] : []),
    next.sid,
  ]);
  map.set(cid, { ...next, sids: [...sids] });
}

// ── Model error classification ───────────────────────────────────────────

export function classifyModelError(raw: string): {
  label: string;
  detail: string;
} {
  const msg = (raw || "").trim();
  if (!msg) return { label: "未知", detail: "模型没有返回任何内容" };

  const flat = msg.replace(/\s+/g, " ");
  const status = /^([1-5]\d\d)\b/.exec(flat)?.[1];
  const code = status ?? flat.slice(0, 80).match(/\b([45]\d\d)\b/)?.[1] ?? "";

  const detail =
    flat.length > 300 ? flat.slice(0, 300).replace(/\s+$/, "") + "…" : flat;
  const withDetail = (label: string): { label: string; detail: string } => ({
    label,
    detail: detail ? `${label}：${detail}` : label,
  });

  if (code) {
    if (code === "400") return withDetail("400 请求被拒绝");
    if (code === "401" || code === "403") return withDetail("401/403 凭据无效");
    if (code === "404") {
      return /\/v\d+\/v\d+\//.test(flat)
        ? withDetail("404 端点不存在（路径重复，检查 baseUrl 末尾的 /v1）")
        : withDetail("404 端点或模型不存在");
    }
    if (code === "408") return withDetail("408 请求超时");
    if (code === "413") return withDetail("413 请求体过大");
    if (code === "422") return withDetail("422 参数校验失败");
    if (code === "429") return withDetail("429 触发限流");
    if (code === "500") return withDetail("500 服务端错误");
    if (code === "502") return withDetail("502 网关错误");
    if (code === "503") return withDetail("503 服务暂不可用");
    if (code === "504") return withDetail("504 网关超时");
    if (/^5\d\d$/.test(code)) return withDetail(`${code} 服务端错误`);
    if (/^[34]\d\d$/.test(code)) return withDetail(`${code} 请求失败`);
  }

  const lower = flat.toLowerCase();
  const hit = (re: RegExp, label: string) =>
    re.test(lower) ? withDetail(label) : null;

  return (
    hit(
      /context.{0,12}(exceed|length|window)|context_length_exceeded|maximum context|prompt is too long/,
      "上下文超出模型窗口",
    ) ??
    hit(
      /insufficient_(quota|balance)|quota( exceeded|exceeded)?|billing|no credits|out of credits|not activated|arrears/,
      "额度或余额不足",
    ) ??
    hit(
      /model not found|unknown model|does not exist|no such model|model_not_found/,
      "模型不存在",
    ) ??
    hit(/invalid url|invalid_request|bad request/, "400 请求被拒绝") ??
    hit(
      /etimedout|esockettimeout|request timed out|timed? ?out|deadline exceeded/,
      "请求超时",
    ) ??
    hit(/econnrefused|connection refused/, "连接被拒绝（服务未启动？）") ??
    hit(
      /enotfound|getaddrinfo|dns|name or service not known/,
      "DNS 解析失败",
    ) ??
    hit(/econnreset|socket hang up|connection reset/, "连接中断") ??
    hit(/network|fetch failed|failed to fetch/, "网络错误") ??
    hit(/stopReason: error/, "模型返回错误") ??
    withDetail("未知")
  );
}

export function isAbortErrorText(raw: string): boolean {
  const flat = (raw || "").replace(/\s+/g, " ").trim().toLowerCase();
  return flat.length <= 120 && flat.includes("abort");
}

export const INTERRUPTED_NOTE = "*[执行已中断]*";

// ── Project / file helpers ───────────────────────────────────────────────

export function localProjectRoot(dir: string | null): string | null {
  return dir && !isRemoteWorkDir(dir) ? dir : null;
}

export type ResponseBlock = StreamingResponseBlock;

export function closeToolStep(
  s: ExecutionStep,
  failed: boolean,
  finishedAt: number,
): ExecutionStep {
  return {
    ...s,
    status: failed ? ("failed" as const) : ("completed" as const),
    finishedAt,
    duration_s:
      s.startedAt != null
        ? Math.max(0, (finishedAt - s.startedAt) / 1000)
        : s.duration_s,
  };
}

const TEXTUAL_MIME_RE =
  /^(text\/|application\/(json|xml|javascript|typescript|x-sh|csv|yaml|toml|x-www-form-urlencoded)|image\/(svg\+xml))/;
const TEXTUAL_EXT =
  /\.(txt|md|markdown|mdx|json|yml|yaml|toml|csv|ts|tsx|js|jsx|py|java|c|cpp|h|hpp|go|rs|rb|php|sh|bash|zsh|sql|html|htm|css|scss|less|xml|log|env|gitignore|dockerfile|makefile|rst|tex)$/i;

export function isTextualFile(file: File): boolean {
  if (TEXTUAL_MIME_RE.test(file.type)) return true;
  return TEXTUAL_EXT.test(file.name);
}

export async function fileToAttachment(file: File): Promise<FileAttachment> {
  const isImage = file.type.startsWith("image/");
  const dataUrl = await blobToDataUrl(file);
  let compressedDataUrl = dataUrl;
  if (isImage) {
    const compressed = await compressImage(dataUrl);
    if (compressed !== dataUrl) {
      compressedDataUrl = compressed;
    }
  }
  return {
    id: generateId(),
    name: file.name,
    size: file.size,
    mime: file.type || "application/octet-stream",
    kind: isImage ? "image" : isTextualFile(file) ? "text" : "file",
    dataUrl: isImage ? compressedDataUrl : undefined,
    base64: isImage
      ? compressedDataUrl.split(",")[1] || ""
      : isTextualFile(file)
        ? dataUrl.split(",")[1] || ""
        : "",
    path: (file as File & { path?: string }).path,
  };
}

// ── Reasoning effort display ─────────────────────────────────────────────

export const REASONING_OPTIONS: { value: ReasoningEffortLevel; label: string }[] =
  [
    { value: "low", label: "低" },
    { value: "medium", label: "中" },
    { value: "high", label: "高" },
  ];

export function normalizeReasoningDisplay(
  level: ReasoningEffortLevel | undefined,
): ReasoningEffortLevel {
  switch (level) {
    case "medium":
      return "medium";
    case "high":
    case "xhigh":
    case "max":
    case "ultra":
      return "high";
    default:
      return "low";
  }
}

// ── Memory guards / truncation ───────────────────────────────────────────

export const MAX_MESSAGE_CHARS = 200_000;
export const MAX_REASONING_CHARS = 40_000;
export const MAX_STEP_CHARS = 60_000;
export const MAX_STREAM_CHARS = 400_000;
export const TRUNC_MARK = "…[内容过长已截断]";
export const SEED_MARKER = "（系统注入：以下是本次会话恢复的先前对话记录";

export type DisplayItem =
  | { kind: "message"; msg: ChatMessage }
  | { kind: "status"; id: string; text: string; emphasis?: "compress" }
  | { kind: "compressing"; id: string; text: string }
  | { kind: "divider"; id: string; text: string }
  | {
      kind: "fileChanges";
      id: string;
      msg: ChatMessage;
      changes: PendingChange[];
    };

export function truncateStr(
  s: string | undefined,
  max: number,
): string | undefined {
  if (!s || s.length <= max) return s;
  return s.slice(0, max) + TRUNC_MARK;
}

export function truncateSteps(
  steps: ExecutionStep[] | undefined,
): ExecutionStep[] | undefined {
  if (!steps || steps.length === 0) return steps;
  let changed = false;
  const next = steps.map((st) => {
    const content = truncateStr(st.content, MAX_STEP_CHARS);
    const output = truncateStr(st.output, MAX_STEP_CHARS);
    const logs = st.logs
      ? st.logs.map((l) => truncateStr(l, MAX_STEP_CHARS) ?? l)
      : st.logs;
    const subSteps = truncateSteps(st.subSteps);
    if (
      content === st.content &&
      output === st.output &&
      logs === st.logs &&
      subSteps === st.subSteps
    )
      return st;
    changed = true;
    return { ...st, content: content ?? "", output, logs, subSteps };
  });
  return changed ? next : steps;
}

export function truncateBlocks(
  blocks: ChatMessage["blocks"],
): ChatMessage["blocks"] {
  if (!blocks || blocks.length === 0) return blocks;
  let changed = false;
  const next = blocks.map((b) => {
    if (b.type === "tool_group") {
      const steps = truncateSteps(b.steps) ?? b.steps;
      if (steps !== b.steps) {
        changed = true;
        return { ...b, steps };
      }
      return b;
    }
    if (b.type === "file_change") return b;
    const content = truncateStr(b.content, MAX_MESSAGE_CHARS);
    if (content === b.content) return b;
    changed = true;
    return { ...b, content: content ?? "" };
  });
  return changed ? next : blocks;
}

export function collectFileChanges(
  blocks: readonly { type: string; changes?: PendingChange[] }[],
): PendingChange[] {
  const byFile = new Map<string, PendingChange>();
  for (const block of blocks) {
    if (block.type === "file_change" && block.changes) {
      for (const change of block.changes) {
        if (change.fileId) byFile.set(change.fileId, change);
      }
    }
  }
  return [...byFile.values()];
}

export function truncateMessage(m: ChatMessage): ChatMessage {
  const content = truncateStr(m.content, MAX_MESSAGE_CHARS);
  const reasoning = truncateStr(m.reasoning, MAX_REASONING_CHARS);
  const steps = truncateSteps(m.steps);
  const blocks = truncateBlocks(m.blocks);
  if (
    content === m.content &&
    reasoning === m.reasoning &&
    steps === m.steps &&
    blocks === m.blocks
  )
    return m;
  return { ...m, content: content ?? "", reasoning, steps, blocks };
}

// ── Input history ────────────────────────────────────────────────────────

export const EMPTY_LINKS: LinkAttachment[] = [];

const INPUT_HISTORY_KEY = "helix.inputHistory";
export const INPUT_HISTORY_MAX = 50;

export function loadInputHistory(): string[] {
  try {
    const raw = window.localStorage.getItem(INPUT_HISTORY_KEY);
    const arr: unknown = raw ? JSON.parse(raw) : null;
    if (Array.isArray(arr)) {
      return arr
        .filter((s): s is string => typeof s === "string")
        .slice(-INPUT_HISTORY_MAX);
    }
  } catch {
    /* 存储损坏就当空历史 */
  }
  return [];
}

export function saveInputHistory(list: string[]): void {
  try {
    window.localStorage.setItem(INPUT_HISTORY_KEY, JSON.stringify(list));
  } catch {
    /* localStorage 不可用时历史不持久化，不影响输入 */
  }
}
