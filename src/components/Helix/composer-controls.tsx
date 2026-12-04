"use client";

// 输入框工具条上的三个独立控件，从 agent-flow-panel.tsx 抽出。
// 三者都自包含：只读 store / props / import，不碰主组件作用域。

import {
  Check,
  ChevronDown,
  ListChecks,
  ListOrdered,
  MessageSquarePlus,
} from "lucide-react";
import React, { useState, useRef, useEffect, useCallback } from "react";
import { createPortal } from "react-dom";
import { isElectron, helixApi, sendRpc } from "@/lib/electron-bridge";
import type { ReasoningEffortLevel } from "@/stores/helix-types";
import { useHelixStore } from "@/stores/helix-store";
import {
  normalizeReasoningDisplay,
  REASONING_OPTIONS,
} from "./agent-flow-panel-utils";

export function ReasoningEffortControl({
  value,
  onChange,
  inline = false,
}: {
  value: ReasoningEffortLevel;
  onChange: (_v: ReasoningEffortLevel) => void;
  /** 嵌在模型面板里时直接铺开滑杆，不再自带触发按钮和独立浮层。 */
  inline?: boolean;
}) {
  // 按当前模型能力收敛可选档：不同 provider 暴露的等级不同（有的没有
  // xhigh/max，有的不支持推理）。不收敛的话，用户选了个模型不支持的档，
  // pi 会在发送时静默裁剪，而界面还显示着选中的那个。
  // null = 还没拿到能力表（首次挂载 / 非 Electron），先全量显示。
  const [levels, setLevels] = useState<Set<string> | null>(null);
  const activeProvider = useHelixStore((s) => s.apiConfig?.provider);
  const activeModel = useHelixStore((s) => s.activeModel);

  // 回显用的归一化值：store 里可能是 xhigh/minimal/off 等三档之外的值
  // （旧版本留下的、或其他面板设的），先归一到低/中/高，再拿去匹配选项。
  // 注意只影响**显示**——onChange 传出去的仍是用户新选的三档原值。
  const displayValue = normalizeReasoningDisplay(value);

  useEffect(() => {
    if (!isElectron()) return;
    let cancelled = false;
    void (async () => {
      const api = helixApi();
      if (!api) return;
      try {
        const r = (await api.send("get_available_thinking_levels")) as
          | { levels?: unknown }
          | null;
        const arr = Array.isArray(r?.levels)
          ? (r!.levels as unknown[]).filter(
              (x): x is string => typeof x === "string",
            )
          : null;
        if (cancelled || !arr || arr.length === 0) return;
        setLevels(new Set(arr));
        // 当前选择不被这个模型支持时，自动收敛到第一个支持的档（按档位序），
        // 而不是等 pi 在发送时静默裁剪。
        //
        // 用 displayValue 而不是原 value 判断：模型只支持 medium 时，store 里
        // 的 xhigh 归一到 high 后仍不被支持，会正确触发收敛；若用原值判断，
        // xhigh 恰好在 arr 里就不会收敛，但用户看到的却是「高」。
        if (!arr.includes(displayValue)) {
          const fallback = REASONING_OPTIONS.find((o) => arr.includes(o.value));
          if (fallback && fallback.value !== displayValue)
            onChange(fallback.value);
        }
      } catch {
        /* 拿不到能力表就不收敛，保持全量可选 */
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [activeProvider, activeModel, displayValue, onChange]);

  // 只保留模型支持的三档。能力表里可能有 minimal/xhigh 等值，它们不在
  // REASONING_OPTIONS 里，filter 后自然消失。
  // 极端情况：模型只暴露了三档之外的值（如只有 minimal）→ options 为空，
  // 此时退化为全量三档，避免下拉变空、控件失效。
  const filtered = levels
    ? REASONING_OPTIONS.filter((o) => levels.has(o.value))
    : REASONING_OPTIONS;
  const options = filtered.length > 0 ? filtered : REASONING_OPTIONS;
  const idx = options.findIndex((o) => o.value === displayValue);
  // 兜底档用「中」而不是数组末位：归一化后 displayValue 必定是 low/medium/
  // high 之一，正常情况下 idx >= 0。真落到这里说明 options 被能力表过滤得
  // 极奇怪（比如只剩 high），此时选中间档比选最高档更稳妥——「高」会明显
  // 拉慢每轮响应。
  const fallbackIdx = options.findIndex((o) => o.value === "medium");
  const safeIdx =
    idx >= 0
      ? idx
      : fallbackIdx >= 0
        ? fallbackIdx
        : Math.floor(options.length / 2);
  const current = options[safeIdx];

  const [open, setOpen] = useState(false);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const [panelStyle, setPanelStyle] = useState<React.CSSProperties>({});

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      const t = e.target as Node;
      if (triggerRef.current?.contains(t)) return;
      if (panelRef.current?.contains(t)) return;
      setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  const toggle = () => {
    if (!open && triggerRef.current) {
      const r = triggerRef.current.getBoundingClientRect();
      const panelWidth = 192; // w-48
      let left = r.left + r.width / 2 - panelWidth / 2;
      left = Math.max(8, Math.min(left, window.innerWidth - panelWidth - 8));
      setPanelStyle({
        position: "fixed",
        left,
        bottom: window.innerHeight - r.top + 8,
        zIndex: 50,
      });
    }
    setOpen((v) => !v);
  };

  const trackRef = useRef<HTMLDivElement>(null);
  const [isDragging, setIsDragging] = useState(false);

  const handlePos = useCallback(
    (clientX: number) => {
      if (!trackRef.current) return;
      const r = trackRef.current.getBoundingClientRect();
      const x = Math.min(Math.max(clientX - r.left, 0), r.width);
      const ratio = x / r.width;
      const max = Math.max(0, options.length - 1);
      const nextIdx = Math.max(0, Math.min(max, Math.round(ratio * max)));
      const nextValue = options[nextIdx].value;
      // 与 displayValue 比较而不是原 value：原值可能是 xhigh 等三档之外的值，
      // 那样每次拖动都会判定「变化了」并重复 onChange，尽管用户拖到的是同一档。
      if (nextValue !== displayValue) onChange(nextValue);
    },
    [options, displayValue, onChange],
  );

  const onPointerDown = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      e.preventDefault();
      setIsDragging(true);
      e.currentTarget.setPointerCapture(e.pointerId);
      handlePos(e.clientX);
    },
    [handlePos],
  );

  const onPointerMove = useCallback(
    (e: React.PointerEvent<HTMLDivElement>) => {
      if (!isDragging) return;
      handlePos(e.clientX);
    },
    [isDragging, handlePos],
  );

  const onPointerUp = useCallback((e: React.PointerEvent<HTMLDivElement>) => {
    setIsDragging(false);
    try {
      e.currentTarget.releasePointerCapture(e.pointerId);
    } catch {
      /* no-op */
    }
  }, []);

  // 连续滑杆视觉：渐变轨道（绿→蓝）+ 流光 + 白色圆形滑块，对齐参考图。
  // 底层仍只暴露 low/medium/high 三档（pi 协议只认这三档），拖动吸附到最近
  // 档位；渐变只是把离散三档呈现成连续仪表，不改变通信值。
  const knobLeft = `${(safeIdx / Math.max(1, options.length - 1)) * 100}%`;
  const track = (
    <div
      ref={trackRef}
      className="relative h-3 rounded-full cursor-pointer touch-none select-none"
      style={{
        background:
          "linear-gradient(90deg, #10b981 0%, #22c55e 32%, #0ea5e9 68%, #3b82f6 100%)",
      }}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerLeave={onPointerUp}
    >
      {/* 流光：白色高光沿轨道扫过（定义在 globals.css）。用独立容器裁剪，
          不裁到比轨道更高的圆形滑块。 */}
      <span className="pointer-events-none absolute inset-0 overflow-hidden rounded-full">
        <span className="reasoning-slider-sheen" />
      </span>
      <span
        className="pointer-events-none absolute top-1/2 size-4 -translate-x-1/2 -translate-y-1/2 rounded-full border border-black/10 bg-white shadow-[0_1px_3px_rgba(0,0,0,0.3)] transition-[left] duration-200"
        style={{ left: knobLeft }}
      />
    </div>
  );

  // 和模型合为一体：面板里直接铺开滑杆，不再需要「点一下再弹一层」。
  if (inline) {
    return (
      <div className="px-2 py-2 select-none">
        <div className="mb-2 flex items-center justify-between">
          <span className="ui-text-sm2 font-medium text-foreground/60">
            思考强度
          </span>
          <span className="ui-text-sm2 font-medium text-primary">
            {current.label}
          </span>
        </div>
        {track}
      </div>
    );
  }

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        onClick={toggle}
        className="ui-text-sm2 font-medium text-muted-foreground hover:text-foreground px-2.5 h-8 w-14 rounded-xl hover:bg-muted/50 transition-all duration-200 whitespace-nowrap text-center"
      >
        {current.label}
      </button>
      {open &&
        createPortal(
          <div
            ref={panelRef}
            style={panelStyle}
            className="p-2 bg-card border border-border/40 rounded-xl shadow-2xl flex flex-col gap-1 w-48 select-none animate-scale-in"
          >
            <div className="flex items-center justify-between">
              <span className="ui-text-sm2 font-medium text-foreground/60">
                推理强度
              </span>
              <span className="ui-text-sm2 font-medium text-primary">
                {current.label}
              </span>
            </div>
            {track}
          </div>,
          document.body,
        )}
    </>
  );
}

export function PendingQueueIndicator() {
  const sessionId = useHelixStore((s) => s.currentSessionId);
  const q = useHelixStore(
    (s) => (sessionId ? s.pendingQueues[sessionId] : undefined),
  );
  const [busy, setBusy] = useState(false);

  const count = (q?.steering ?? 0) + (q?.followUp ?? 0);

  const clear = useCallback(async () => {
    if (busy) return;
    setBusy(true);
    try {
      await sendRpc("clear_queue");
      // clear_queue 后 pi 会回推一条 queue_update；这里先本地归零，
      // 避免事件到达前的空档里还在显示旧数字。
      if (sessionId) {
        useHelixStore.getState().setPendingQueue(sessionId, {
          steering: 0,
          followUp: 0,
        });
      }
    } catch {
      // 排队只是提示，清不掉也不要刷错误。
    } finally {
      setBusy(false);
    }
  }, [busy, sessionId]);

  if (count <= 0) return null;
  return (
    <button
      type="button"
      onClick={() => void clear()}
      data-tip={
        q && q.steering > 0 && q.followUp > 0
          ? `方向 ${q.steering} / 后续 ${q.followUp}，点击清空`
          : q && q.steering > 0
            ? `${q.steering} 条方向消息，点击清空`
            : `${q?.followUp ?? 0} 条后续消息，点击清空`
      }
      className="shrink-0 h-7 px-2 rounded-lg flex items-center gap-1 text-amber-600 dark:text-amber-400 hover:bg-amber-400/15 transition-colors"
    >
      <span className="size-1.5 rounded-full bg-amber-500 animate-pulse" />
    </button>
  );
}

// 忙时行为两档：决定「正在跑时按 Enter」把这条消息怎么处理。
//  - steer = 插话：等当前工具调用结束、下一次 LLM 调用前注入
//  - followUp = 排队：本轮完全跑完后投递
const BUSY_BEHAVIOR_OPTIONS = [
  {
    value: "steer" as const,
    label: "插话",
    tip: "等当前工具调用结束、下一次 LLM 调用前注入",
    icon: MessageSquarePlus,
  },
  {
    value: "followUp" as const,
    label: "排队",
    tip: "等本轮完全跑完再投递",
    icon: ListChecks,
  },
];

export function BusyBehaviorSelector({
  compact = false,
}: {
  compact?: boolean;
}) {
  const behavior = useHelixStore((s) => s.busyBehavior);
  const setBusy = useHelixStore((s) => s.setBusyBehavior);
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const panelRef = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState<{ left: number; bottom: number } | null>(null);

  // portal 到 body + fixed 定位：弹层放进带 backdrop-filter 的输入卡时，
  // WebView2 分数缩放 (125%/150% DPI) 会触发合成 bug——背景不绘制。定位与
  // 视口顶 clamp 规则同模型下拉。
  const computePos = useCallback(() => {
    const r = ref.current?.getBoundingClientRect();
    if (!r) return null;
    const bottom0 = window.innerHeight - r.top + 8;
    const panelH = panelRef.current?.getBoundingClientRect().height ?? 0;
    const bottom =
      panelH > 0
        ? Math.min(bottom0, Math.max(8, window.innerHeight - panelH - 8))
        : bottom0;
    return { left: Math.round(r.left), bottom: Math.round(bottom) };
  }, []);

  const openMenu = () => {
    setOpen((v) => !v);
    // 首帧同步算位（面板未挂载，clamp 由下方 effect 补）。
    setPos(computePos());
  };

  // 外点关闭：portal 面板不在外壳 ref 树内，两个 ref 都要查。
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (
        !ref.current?.contains(e.target as Node) &&
        !panelRef.current?.contains(e.target as Node)
      )
        setOpen(false);
    };
    document.addEventListener("mousedown", onDown);
    return () => document.removeEventListener("mousedown", onDown);
  }, [open]);

  // 跟随：scroll/resize 重算位置，ResizeObserver 补面板首帧的视口顶 clamp。
  useEffect(() => {
    if (!open) {
      setPos(null);
      return;
    }
    const update = () => {
      const next = computePos();
      if (next)
        setPos((prev) =>
          prev && prev.left === next.left && prev.bottom === next.bottom
            ? prev
            : next,
        );
    };
    update();
    let ro: ResizeObserver | undefined;
    if (typeof ResizeObserver !== "undefined" && panelRef.current) {
      ro = new ResizeObserver(update);
      ro.observe(panelRef.current);
    }
    window.addEventListener("scroll", update, true);
    window.addEventListener("resize", update);
    return () => {
      ro?.disconnect();
      window.removeEventListener("scroll", update, true);
      window.removeEventListener("resize", update);
    };
  }, [open, computePos]);

  const cur = BUSY_BEHAVIOR_OPTIONS.find((o) => o.value === behavior);

  return (
    <div className="relative shrink-0" ref={ref}>
      <button
        type="button"
        onClick={openMenu}
        className="flex items-center gap-1.5 px-2.5 h-8 rounded-xl ui-text-sm2 transition-colors duration-150 text-muted-foreground hover:text-foreground hover:bg-muted/50"
      >
        <ListOrdered className="size-3.5 shrink-0" />
        {!compact && (
          <span className="truncate">{cur?.label ?? "插话"}</span>
        )}
        <ChevronDown className="size-3" />
      </button>
      {open &&
        pos &&
        createPortal(
          <div
            ref={panelRef}
            style={{ position: "fixed", left: pos.left, bottom: pos.bottom }}
            className="w-[260px] bg-card rounded-lg border border-border/40 shadow-xl py-0.5 z-50 animate-scale-in"
          >
            {BUSY_BEHAVIOR_OPTIONS.map((o) => {
              const Icon = o.icon;
              const active = behavior === o.value;
              return (
                <button
                  key={o.value}
                  type="button"
                  onClick={() => {
                    setBusy(o.value);
                    setOpen(false);
                  }}
                  className={`w-full flex items-start gap-2 px-2 py-1 text-left hover:bg-muted transition-colors ${active ? "bg-primary/5" : ""}`}
                >
                  <div className="mt-0.5 shrink-0 w-5 h-5 rounded-full bg-muted flex items-center justify-center">
                    <Icon className="size-3 text-foreground/70" />
                  </div>
                  <div className="flex-1 min-w-0">
                    <div className="ui-text-sm2 font-medium text-foreground leading-tight">
                      {o.label}
                    </div>
                    <div className="text-[calc(var(--helix-transcript-size)*0.78)] text-muted-foreground leading-snug">
                      {o.tip}
                    </div>
                  </div>
                  {active && (
                    <div className="mt-0.5 shrink-0">
                      <Check className="size-3.5 text-primary" />
                    </div>
                  )}
                </button>
              );
            })}
          </div>,
          document.body,
        )}
    </div>
  );
}
