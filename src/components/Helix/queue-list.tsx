"use client";

// 输入队列（模型思考中发出的消息）展示与行内编辑。
// 从 agent-flow-panel.tsx 抽出：状态与回调仍由主组件持有（handleRun 会用到），
// 这里只做受控渲染。

import { Check, ListChecks, Pencil, Send, Trash2, X } from "lucide-react";
import type { RefObject } from "react";

export interface QueueItem {
  id: string;
  text: string;
  ts: number;
}

interface QueueListProps {
  items: QueueItem[];
  editingId: string | null;
  editingText: string;
  editRef: RefObject<HTMLTextAreaElement | null>;
  flushLabel: string;
  onTextChange: (text: string) => void;
  onSave: (id: string) => void;
  onCancel: () => void;
  onFlush: (id: string) => void;
  onStartEdit: (item: QueueItem) => void;
  onDelete: (id: string) => void;
}

export function QueueList({
  items,
  editingId,
  editingText,
  editRef,
  flushLabel,
  onTextChange,
  onSave,
  onCancel,
  onFlush,
  onStartEdit,
  onDelete,
}: QueueListProps) {
  if (items.length === 0) return null;
  return (
    <div className="mb-1.5 flex flex-col gap-1.5 max-h-48 overflow-y-auto">
      {items.map((item) => {
        const editing = editingId === item.id;
        return (
          <div
            key={item.id}
            className="flex items-center gap-3 rounded-xl border border-border/30 bg-muted/20 px-3 py-2.5"
          >
            <ListChecks className="size-4 shrink-0 text-muted-foreground/70" />
            {editing ? (
              <div className="flex-1 min-w-0">
                <textarea
                  ref={editRef}
                  value={editingText}
                  onChange={(e) => {
                    onTextChange(e.target.value);
                    const el = e.target;
                    el.style.height = "auto";
                    el.style.height = Math.min(el.scrollHeight, 140) + "px";
                  }}
                  onKeyDown={(e) => {
                    e.stopPropagation();
                    if (e.key === "Enter" && !e.shiftKey) {
                      e.preventDefault();
                      onSave(item.id);
                    } else if (e.key === "Escape") {
                      e.preventDefault();
                      onCancel();
                    }
                  }}
                  rows={1}
                  className="w-full resize-none bg-transparent text-[length:var(--helix-transcript-size)] leading-[1.45] break-all overflow-y-auto max-h-[140px] caret-foreground"
                />
                <p className="text-[calc(var(--helix-transcript-size)*0.7143)] text-muted-foreground/50 mt-0.5">
                  Enter 保存 · Esc 取消
                </p>
              </div>
            ) : (
              <p className="flex-1 min-w-0 text-[length:var(--helix-transcript-size)] whitespace-pre-wrap break-all line-clamp-3 text-foreground/90">
                {item.text}
              </p>
            )}
            <div className="flex shrink-0 items-center gap-1.5">
              {editing ? (
                <>
                  <button
                    type="button"
                    onClick={() => onSave(item.id)}
                    className="flex items-center gap-1 h-7 px-2 rounded-lg text-[calc(var(--helix-transcript-size)*0.8571)] border border-primary/40 bg-primary/10 text-primary hover:bg-primary/20 transition-colors"
                  >
                    <Check className="size-3" />
                    保存
                  </button>
                  <button
                    type="button"
                    onClick={onCancel}
                    className="flex items-center gap-1 h-7 px-2 rounded-lg text-[calc(var(--helix-transcript-size)*0.8571)] border border-border/40 bg-muted/30 text-muted-foreground hover:bg-muted/50 transition-colors"
                  >
                    <X className="size-3" />
                    取消
                  </button>
                </>
              ) : (
                <button
                  type="button"
                  onClick={() => onFlush(item.id)}
                  className="flex items-center gap-1 h-7 px-2 rounded-lg text-[calc(var(--helix-transcript-size)*0.8571)] border border-orange-400/40 bg-orange-500/10 text-orange-500 hover:bg-orange-500/20 transition-colors"
                >
                  <Send className="size-3" />
                  {flushLabel}
                  <span className="opacity-60">(不停)</span>
                </button>
              )}
              {!editing && (
                <button
                  type="button"
                  onClick={() => onStartEdit(item)}
                  className="flex items-center gap-1 h-7 px-2 rounded-lg text-[calc(var(--helix-transcript-size)*0.8571)] border border-border/40 bg-muted/30 text-muted-foreground hover:bg-muted/50 transition-colors"
                >
                  <Pencil className="size-3" />
                  编辑
                </button>
              )}
              <button
                type="button"
                onClick={() => onDelete(item.id)}
                className="flex items-center gap-1 h-7 px-2 rounded-lg text-[calc(var(--helix-transcript-size)*0.8571)] border border-border/40 bg-muted/30 text-muted-foreground hover:bg-destructive/10 hover:text-destructive transition-colors"
              >
                <Trash2 className="size-3" />
                删除
              </button>
            </div>
          </div>
        );
      })}
    </div>
  );
}
