"use client";

// 新对话屏顶部的「选择项目」芯片。从 agent-flow-panel.tsx 抽出：
// 下拉的开合状态由主组件持有（它的外点关闭 effect 统一管所有下拉），
// 这里只负责渲染 + 两个动作回调。

import { Cloud, Folder, FolderPlus, Server } from "lucide-react";
import { electronDialog, isElectron } from "@/lib/electron-bridge";
import {
  findServiceByRemoteWorkDir,
  parseRemoteWorkDir,
  remoteAvailable,
  remoteProjectLabel,
} from "@/lib/remote-projects";
import type { ExternalService } from "@/stores/helix-store";

interface ProjectChipProps {
  projectWorkDir: string | null;
  externalServices: ExternalService[];
  open: boolean;
  onToggle: () => void;
  onClose: () => void;
  /** 选中一个本地目录（主组件负责 setWorkDir + 清会话状态）。 */
  onSelectDir: (dir: string) => void;
  /** 打开「添加远程项目」向导。 */
  onOpenRemoteWizard: () => void;
  dropdownRef: React.RefObject<HTMLDivElement | null>;
}

export function ProjectChip({
  projectWorkDir,
  externalServices,
  open,
  onToggle,
  onClose,
  onSelectDir,
  onOpenRemoteWizard,
  dropdownRef,
}: ProjectChipProps) {
  const chipRemoteKey = parseRemoteWorkDir(projectWorkDir);
  const chipService = chipRemoteKey
    ? findServiceByRemoteWorkDir(externalServices, projectWorkDir)
    : null;

  return (
    <div className="relative" ref={dropdownRef}>
      <button
        type="button"
        onClick={onToggle}
        className="flex items-center gap-1.5 px-1.5 py-1 rounded-lg ui-text-sm2 text-foreground/70 hover:text-foreground hover:bg-accent/60 transition-colors"
        data-tip="选择项目目录"
      >
        {chipRemoteKey ? (
          <Server className="size-3.5 shrink-0 text-emerald-500" />
        ) : (
          <Folder className="size-3.5 shrink-0 text-amber-500" />
        )}
        <span
          className="max-w-[160px] truncate"
          title={
            chipRemoteKey
              ? `agent 在远端：${chipRemoteKey.targetKey}/${chipRemoteKey.remotePath ?? "home"}`
              : (projectWorkDir ?? "")
          }
        >
          {chipRemoteKey
            ? chipService
              ? remoteProjectLabel(chipService)
              : chipRemoteKey.targetKey
            : projectWorkDir
              ? projectWorkDir.split(/[\\/]/).pop() || projectWorkDir
              : "选择项目"}
        </span>
      </button>
      {open && (
        <div className="absolute bottom-full left-0 mb-2 w-[120px] bg-card border border-border/40 rounded-xl shadow-xl z-50 animate-scale-in p-1.5">
          <button
            type="button"
            onClick={async () => {
              onClose();
              if (!isElectron()) return;
              try {
                const dir = await electronDialog.openDirectory();
                if (dir) await onSelectDir(dir);
              } catch (e) {
                console.error("[selectWorkDir] openDirectory failed:", e);
              }
            }}
            className="w-full flex items-center gap-2 px-2 py-1.5 ui-text-sm2 rounded-lg text-foreground/70 hover:bg-accent hover:text-foreground transition-colors"
          >
            <FolderPlus className="size-3.5 shrink-0" />
            本地目录
          </button>
          {remoteAvailable() && (
            <div className="mt-1.5 pt-1.5 border-t border-border/30">
              <button
                type="button"
                onClick={() => {
                  onClose();
                  onOpenRemoteWizard();
                }}
                className="w-full flex items-center gap-2 px-2 py-1.5 ui-text-sm2 rounded-lg text-foreground/70 hover:bg-accent hover:text-foreground transition-colors"
              >
                <Cloud className="size-3.5 shrink-0" />
                远程项目
              </button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
