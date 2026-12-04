/**
 * Debug logger — only outputs in development builds or when HELIX_DEBUG=1.
 * Usage: import { debug, warn } from '@/lib/logger'; debug('msg', data)
 */
const enabled =
  typeof process !== "undefined" &&
  (process.env.NODE_ENV === "development" ||
    process.env.HELIX_DEBUG === "1" ||
    process.env.NEXT_PUBLIC_HELIX_DEBUG === "1");

export function debug(...args: unknown[]) {
  if (enabled) {
    console.log("[helix]", ...args);
    try {
      const k = "helix_trace";
      const arr = JSON.parse(localStorage.getItem(k) || "[]");
      arr.push({
        t: Date.now(),
        m: args
          .map((a) =>
            typeof a === "object" && a !== null ? JSON.stringify(a) : String(a),
          )
          .join(" "),
      });
      while (arr.length > 3000) arr.shift();
      localStorage.setItem(k, JSON.stringify(arr));
    } catch { /* empty */}
  }
}

export function warn(...args: unknown[]) {
  if (enabled) {
    console.warn("[helix]", ...args);
    try {
      const k = "helix_trace";
      const arr = JSON.parse(localStorage.getItem(k) || "[]");
      arr.push({
        t: Date.now(),
        m:
          "[warn] " +
          args
            .map((a) =>
              typeof a === "object" && a !== null
                ? JSON.stringify(a)
                : String(a),
            )
            .join(" "),
      });
      while (arr.length > 3000) arr.shift();
      localStorage.setItem(k, JSON.stringify(arr));
    } catch { /* empty */}
  }
}

export function error(...args: unknown[]) {
  // Always log errors — even in production
  console.error("[helix]", ...args);
}

/**
 * 审批 / 反问卡埋点已停用：不再经 `helix_trace` 写盘。
 *
 * 保留函数签名，agent-flow-panel 里二十多处调用点保持原样（全是 no-op，
 * 不发 IPC、不写 localStorage）。要恢复日志只需在这里重新接一个 sink。
 */
export function traceCard(
  _event: string,
  _fields: Record<string, unknown> = {},
) {}
