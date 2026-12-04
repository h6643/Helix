/**
 * pi 扩展「例行播报」识别 —— 集中判定，避免各处重复硬编码前缀。
 *
 * 背景：pi-hermes-memory 在每次会话启动时做 session backfill，完成后用
 * `ui.notify` 播一条「🧠 Session backfill complete: ...」。常驻网关把它归到
 * model/warning 兜底通道，agent-flow-panel 据此静默丢弃。判定集中在这里，
 * 避免各处重复硬编码前缀。
 */

const SESSION_BACKFILL_PREFIX = "🧠 Session backfill";

/** 是否为 pi-hermes-memory 的 session backfill 例行播报。 */
export function isSessionBackfillNotice(text: string): boolean {
  const t = text.trim();
  return (
    t.startsWith(SESSION_BACKFILL_PREFIX) ||
    t.includes("Session backfill complete")
  );
}

/**
 * 播报 → toast 描述。格式固定（见 pi-hermes-memory 的 formatBackfillResult）：
 *   「🧠 Session backfill complete: N indexed, M skipped, K messages[后缀].」
 * 拆出来拼成中文；解析不出时回退到剥掉前缀的原文，文案变化也不丢信息。
 */
export function sessionBackfillDetail(text: string): string {
  const stripped = text.trim().replace(/^🧠\s*Session backfill complete:\s*/i, "");
  const m = /^(\d+)\s+indexed,\s*(\d+)\s+skipped,\s*(\d+)\s+messages/i.exec(stripped);
  return m ? `索引 ${m[1]} 条，跳过 ${m[2]} 条，消息 ${m[3]} 条` : stripped;
}
