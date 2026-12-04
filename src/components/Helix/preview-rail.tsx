"use client";

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Camera,
  ChevronLeft,
  ChevronRight,
  ExternalLink,
  Globe,
  MousePointer2,
  RotateCw,
} from "lucide-react";
import React, { useCallback, useEffect, useRef, useState } from "react";
import { capturePagePng, resolveHandoffByUser } from "@/lib/browser-automation";
import { electronShell } from "@/lib/electron-bridge";
import { isTauri } from "@/lib/tauri-bridge";
import { cleanUrl, normalizeUrl, summarizeUrl } from "@/lib/url-utils";
import { useHelixStore } from "@/stores/helix-store";

/** 几何同步的兜底周期。几何真相在 DOM，但**不能靠轮询**去发现它变了：
 *  以前这里是 60ms 的 setInterval，每次都要 getBoundingClientRect + 5 次
 *  elementFromPoint + 遍历 body 子节点 getComputedStyle —— 右侧栏停在浏览器面时
 *  主线程每秒要付 ~84 次命中测试，点击触发重渲染还会让回调积压后连发（每个都强制
 *  flush 布局），表现为「点一下就卡死」。现在改成事件驱动（尺寸 / 浮层 / 滚动 /
 *  窗口变化）+ rAF 合并，这个 1.5s 只是防止漏触发的兜底。 */
const SYNC_FALLBACK_MS = 1500;

/** 遮挡采样的内缩距离：贴边的点会打到相邻元素的边界上。 */
const OCCLUDE_INSET = 4;

/**
 * 内置浏览器：右侧栏每个页面一条**原生子窗口**（后端见 src-tauri/src/browser_webview.rs）。
 *
 * 为什么不用 iframe：主 webview 里的 `<iframe>` 对绝大多数外网站会被
 * X-Frame-Options / CSP frame-ancestors 直接拒掉，只能退回 page_fetch 抓来的静态
 * 快照 —— 那就是「能看、点不动」。子窗口是真浏览器内核，链接、表单、脚本、cookie
 * 全都正常。非 Tauri 运行时（serve 模式在真浏览器里打开）开不出子窗口，退回 iframe。
 *
 * 子窗口永远浮在 DOM 之上，z-index 管不住它，所以「面板被 Helix 自己的浮层盖住」时
 * 必须让它让路 —— 遮挡判定见 isOccluded，DOM 几何是可见性的唯一真相。
 */

/** body 直属、会挡住原生子窗口的浮层候选：fixed + 可交互 + z >= 50。
 *
 *  这份清单**必须缓存**：早先每个 tick 都对 body 的每个直属子节点调
 *  getComputedStyle（强制 style recalc），而真正命中的通常只有 0~2 个 —— 这是
 *  「点击右侧栏就卡死」的一半来源。只在 body 直属节点增删、或其 class/style 变化
 *  时重建（调用方挂着 MutationObserver）。
 *
 *  z 阈值 50：菜单 z-[200]、toast z-[60]、命令面板 z-[310] 都在之上；更低的是
 *  面板内局部元素，不经过 body。pointer-events:none 的（tooltip 就是）不会挡住
 *  鼠标，也不挡子窗口的观感，直接排除。 */
function collectOccluders(): HTMLElement[] {
  const list: HTMLElement[] = [];
  for (const node of document.body.children) {
    if (!(node instanceof HTMLElement)) continue;
    const s = getComputedStyle(node);
    if (s.position !== "fixed" || s.pointerEvents === "none") continue;
    const z = Number(s.zIndex);
    if (!Number.isFinite(z) || z < 50) continue;
    list.push(node);
  }
  return list;
}

/** 面板是否被 Helix 自己的浮层（模态、下拉、命令面板）盖住。两层判定：
 *
 *  1. 五点采样（中心 + 四角）：抓大浮层 —— 全屏遮罩、大面积弹窗必压中其中一点。
 *  2. occluders 矩形相交：抓「小浮层压大面板」—— 加号菜单、toast 只有一两百
 *     像素宽，挂在角落，五个采样点全落在它外面 → 漏判 → 原生子窗口压住菜单。
 *     这些浮层一律 portal 到 body 且 position:fixed，只要矩形与面板相交就让路。 */
function isOccluded(
  el: HTMLElement,
  r: DOMRect,
  occluders: HTMLElement[],
): boolean {
  const points: Array<[number, number]> = [
    [r.left + r.width / 2, r.top + r.height / 2],
    [r.left + OCCLUDE_INSET, r.top + OCCLUDE_INSET],
    [r.right - OCCLUDE_INSET, r.top + OCCLUDE_INSET],
    [r.left + OCCLUDE_INSET, r.bottom - OCCLUDE_INSET],
    [r.right - OCCLUDE_INSET, r.bottom - OCCLUDE_INSET],
  ];
  const pointHit = points.some(([x, y]) => {
    const top = document.elementFromPoint(x, y);
    // 内容区是原生子窗口的**空占位 div**：真网页在另一条原生窗口里，这块 DOM
    // 通常只有 display:none 的 canvas。elementFromPoint 打上去命中的往往是某个
    // 透明的 fixed 布局层 / portal 容器，旧写法 `!el.contains(top)` 会把这种
    // 正常情况误判成「被浮层盖住」→ occluded 恒 true → visible 恒 false →
    // open 落地后窗口永远停在 1x1 hidden（诊断日志实测：open 之后再无任何
    // visible=true 的 set_rect，拖一下分隔条让 resizing 跳过本判定才显示）。
    // 只认「命中真正的浮层候选（或其子节点）」；全屏覆盖页另有
    // data-helix-overlay 兜底，不依赖这里的采样。
    if (!top || el.contains(top)) return false;
    return occluders.some((o) => o === top || o.contains(top));
  });
  if (pointHit) return true;
  for (const node of occluders) {
    if (el.contains(node)) continue;
    const cr = node.getBoundingClientRect();
    if (cr.width < 1 || cr.height < 1) continue;
    if (
      cr.left < r.right &&
      cr.right > r.left &&
      cr.top < r.bottom &&
      cr.bottom > r.top
    ) {
      return true;
    }
  }
  return false;
}

const PICK_SCRIPT = `
  (function() {
    // 注意：用独立的标志名 —— 父页面 injectPickScript 已设
    // __helixPickerInstalled（防重复 append），脚本内部若检查同一个标志
    // 会因已 true 而直接 return，事件监听器一个都不注册（hover 无高亮、
    // 点击无响应）。这里用 __helixPickerListening 区分。
    if (window.__helixPickerListening) return;
    window.__helixPickerListening = true;
    try { parent.postMessage({ type: 'HELIX_PICKER_READY' }, '*'); } catch (e) {}
    var current = null;
    document.addEventListener('mouseover', function(e) {
      var el = e.target;
      if (!el || el === current) return;
      if (current && current.style) current.style.outline = '';
      current = el;
      if (el.style) { el.style.outline = '2px solid #f59e0b'; el.style.outlineOffset = '-2px'; }
    }, true);
    document.addEventListener('click', function(e) {
      e.preventDefault(); e.stopPropagation();
      var el = e.target;
      if (!el) return;
      if (current && current.style) current.style.outline = '';
      var text = (el.innerText || el.textContent || '').trim().slice(0, 8000);
      var html = (el.outerHTML || '').slice(0, 20000);
      var href = '';
      var src = '';
      try {
        href = el.href || el.getAttribute('href') || '';
        src = el.src || el.getAttribute('src') || '';
      } catch (err) {}
      parent.postMessage({ type: 'HELIX_PICKED', info: {
        tag: (el.tagName || '').toLowerCase(),
        text: text,
        html: html,
        href: href,
        src: src,
        title: document.title || ''
      } }, '*');
    }, true);
    document.addEventListener('keydown', function(e) {
      if (e.key === 'Escape') {
        if (current && current.style) current.style.outline = '';
        parent.postMessage({ type: 'HELIX_PICKED_CANCEL' }, '*');
      }
    }, true);
    document.body.style.cursor = 'crosshair';
  })();
`;

/** 在 srcdoc iframe 的 document 里注入元素选择脚本：hover 高亮、点击选取、
 *  结果通过 parent.postMessage 回传给宿主页面。 */
function injectPickScript(doc: Document) {
  try {
    const view = doc.defaultView as
      | (Window & { __helixPickerInstalled?: boolean })
      | null;
    if (view?.__helixPickerInstalled) return;
    if (view) view.__helixPickerInstalled = true;
    const script = doc.createElement("script");
    script.textContent = PICK_SCRIPT;
    (doc.head || doc.documentElement).appendChild(script);
  } catch {
    /* cross-origin guard — picker just won't attach */
  }
}

/** 工具栏上的后退/前进/刷新打的就是这一页的原生子窗口。 */
function browserHistory(pageId: string, dir: "back" | "forward" | "reload") {
  return invoke("browser_webview_history", { page: pageId, dir });
}

const CTRL_BTN =
  "shrink-0 p-1.5 rounded text-foreground/60 hover:text-foreground hover:bg-accent/60 transition-colors";

/**
 * 浏览器工具栏（右侧栏的第二行）。
 *
 * 只有一条：右侧栏为**当前激活的网页页**渲染它，而不是每页各挂一条 —— 页签是
 * keep-alive 的，每页一条会把这一行叠成一堆。因此它和真正干活的 BrowserView 不是
 * 父子关系，「这一页在加载 / 在选取」都从 store 按 pageId 派生。
 *
 * 地址栏是常驻输入框（不再点一下才展开成胶囊）：没聚焦时显示页面当前 URL，聚焦后
 * 草稿接管，失焦即丢弃 —— 否则页面自己跳转（nav 事件回写 url）会把用户正在敲的
 * 半个地址吃掉。
 */
export function BrowserToolbar({
  pageId,
  url,
  onUrlChange,
}: {
  pageId: string;
  url: string;
  onUrlChange: (url: string) => void;
}) {
  const native = isTauri();
  const loading = useHelixStore((s) => s.browserLoadingPageId === pageId);
  const picking = useHelixStore((s) => s.browserPickPageId === pageId);
  // agent 把这一页交回给人时（browser_handoff）挂出一条窄横幅。读的是 store 里那份
  // 唯一事实，和「写操作是否被锁」同源，所以不会出现横幅还在但工具没锁的分裂。
  const handoff = useHelixStore((s) => s.browserHandoff);
  const handedOff = handoff && handoff.pageId === pageId ? handoff : null;
  // null = 没有草稿，显示页面真实 URL。
  const [draft, setDraft] = useState<string | null>(null);
  const [shooting, setShooting] = useState(false);

  const go = (dir: "back" | "forward" | "reload") => {
    if (!native) return;
    void browserHistory(pageId, dir).catch((e: unknown) =>
      useHelixStore.getState().showToast({
        type: "error",
        title: dir === "reload" ? "刷新失败" : "翻页失败",
        description: String((e as { message?: string })?.message ?? e ?? ""),
      }),
    );
  };

  const commit = (raw: string) => {
    const st = useHelixStore.getState();
    st.setBrowserPickPageId(null);
    const u = cleanUrl(normalizeUrl(raw));
    if (!u) return;
    // 地址没变 → 受控 url 不变，BrowserView 的 effect 不会重新导航，用户按回车要的
    // 就是「再来一次」，所以走刷新。
    if (u === url) go("reload");
    else onUrlChange(u);
  };

  const togglePick = () => {
    const st = useHelixStore.getState();
    if (!url) return;
    st.setBrowserPickPageId(st.browserPickPageId === pageId ? null : pageId);
  };

  // 截图 = WebView2 拍真像素（不是页面里画 canvas，那样拍不到外部样式和图片），
  // 拍完只把 PNG 交给 store 的一次性请求，收件方是聊天面板的输入框：pendingImages
  // 的所有权在那儿，这里不越界去改别人的 state。
  const shoot = async () => {
    const st = useHelixStore.getState();
    if (!url) return;
    setShooting(true);
    try {
      const dataUrl = await capturePagePng(pageId);
      const host = summarizeUrl(url) || "page";
      st.requestComposerImage({
        dataUrl,
        name: `screenshot-${host}.png`,
      });
      st.showToast({
        type: "success",
        title: "已截取网页",
        description: "图片已放进聊天输入框，可以直接问 Agent",
      });
    } catch (e) {
      st.showToast({
        type: "error",
        title: "截图失败",
        description: String((e as { message?: string })?.message ?? e ?? "未知错误"),
      });
    } finally {
      setShooting(false);
    }
  };

  return (
    <div className="flex flex-col shrink-0">
      <div className="flex items-center gap-1 px-2 py-1.5 shrink-0 border-b border-border/20">
        <button
          onClick={() => go("back")}
          disabled={!native}
          className={`${CTRL_BTN} disabled:opacity-30 disabled:hover:bg-transparent`}
          data-tip="后退"
        >
          <ChevronLeft className="size-4" />
        </button>
        <button
          onClick={() => go("forward")}
          disabled={!native}
          className={`${CTRL_BTN} disabled:opacity-30 disabled:hover:bg-transparent`}
          data-tip="前进"
        >
          <ChevronRight className="size-4" />
        </button>
        <button
          onClick={() => go("reload")}
          disabled={!native}
          className={`${CTRL_BTN} disabled:opacity-30 disabled:hover:bg-transparent`}
          data-tip="刷新"
        >
          <RotateCw className={`size-3.5 ${loading ? "animate-spin" : ""}`} />
        </button>
        <div className="flex-1 min-w-0 flex items-center gap-1.5 px-2 py-1 rounded-full border border-border/40 bg-muted/30 focus-within:border-primary/60 focus-within:bg-muted/50 transition-colors">
          <Globe className="size-3 shrink-0 text-muted-foreground/70" />
          <input
            value={draft ?? url}
            onFocus={(e) => setDraft(e.currentTarget.value)}
            onChange={(e) => setDraft(e.target.value)}
            onBlur={() => setDraft(null)}
            onKeyDown={(e) => {
              // 不让按键继续冒泡：全局快捷键会把这里当成命令面板/搜索的触发点。
              e.stopPropagation();
              if (e.key === "Enter") {
                commit(e.currentTarget.value);
                setDraft(null);
                e.currentTarget.blur();
              } else if (e.key === "Escape") {
                setDraft(null);
                e.currentTarget.blur();
              }
            }}
            spellCheck={false}
            placeholder="输入网址，例如 localhost:3000"
            className="flex-1 min-w-0 bg-transparent text-[calc(var(--helix-transcript-size)*0.7857)] text-foreground placeholder:text-muted-foreground/50 outline-none"
          />
        </div>
        <button
          onClick={() => void shoot()}
          disabled={!native || shooting}
          className={`${CTRL_BTN} disabled:opacity-40`}
          data-tip={shooting ? "正在截图…" : "截图，加入聊天输入框"}
        >
          <Camera className={`size-3.5 ${shooting ? "animate-pulse" : ""}`} />
        </button>
        <button
          onClick={togglePick}
          className={`${CTRL_BTN} ${picking ? "text-primary bg-primary/10" : ""}`}
          data-tip={url ? "选取网页元素加入聊天" : "请先打开网页再选取元素"}
        >
          <MousePointer2 className="size-3.5" />
        </button>
        <button
          onClick={() => {
            if (url) void electronShell.open(url);
          }}
          className={CTRL_BTN}
          data-tip="在外部浏览器中打开"
        >
          <ExternalLink className="size-3.5" />
        </button>
      </div>
      {handedOff && (
        <div className="flex items-center gap-2 px-2 py-1 border-b border-amber-500/20 bg-amber-500/10 text-[calc(var(--helix-transcript-size)*0.75)] text-amber-700 dark:text-amber-400">
          <span className="flex-1 min-w-0 truncate">
            {handedOff.waiting ? "Agent 停在这页等你 · " : "人工验证中 · "}
            原因：{handedOff.reason}
          </span>
          <button
            onClick={resolveHandoffByUser}
            className="shrink-0 px-2 py-0.5 rounded-md border border-amber-500/30 bg-amber-500/15 hover:bg-amber-500/25 transition-colors"
            data-tip={
              handedOff.waiting
                ? "解锁该页；Agent 正停在这一步等，点完它立刻继续"
                : "解锁该页，让 Agent 继续操作它"
            }
          >
            我已完成
          </button>
        </div>
      )}
    </div>
  );
}

export function BrowserView({
  pageId,
  url,
  onUrlChange,
  active = true,
}: {
  pageId: string;
  url: string;
  onUrlChange: (url: string) => void;
  /** 这一页当前是否显示在面板上。false = 被 `display:none` 藏起来了。
   *
   *  藏起来的页**绝不能继续跑几何同步**：它每 tick 都要 getBoundingClientRect
   *  （强制 layout），多开几个网页页就是几份白烧的 CPU —— 而用户看不到它。
   *  隐藏的那一刻推一次 visible:false 让原生子窗口让路，之后彻底停手。 */
  active?: boolean;
}) {
  const native = isTauri();
  const call = useCallback(
    (cmd: string, args?: Record<string, unknown>) =>
      invoke(cmd, { page: pageId, ...args }),
    [pageId],
  );

  const [loaded, setLoaded] = useState(cleanUrl(url));
  const loadedRef = useRef(loaded);
  loadedRef.current = loaded;
  // 子窗口当前真正停在哪个 URL。地址栏回读时靠它区分「这页自己跳的」和「外部把新
  // 链接塞给了这一页」：前者绝不能再 navigate 一次，否则每次导航都变成重新加载。
  const appliedRef = useRef("");
  const [error, setError] = useState("");
  const contentRef = useRef<HTMLDivElement | null>(null);
  // 「强制重推一次几何」的入口，由下方几何同步 effect 赋值。子窗口是异步建的
  // （browser_webview_open 在 tokio 线程池，建完才登记窗口），open 落地那一刻
  // 必须重推一次 set_rect：此前那一帧判出的 visible=false 会被 lastKey 记住，
  // 之后再没有几何变化时兜底也是同 key 直接短路，窗口就一直停在 hidden。
  const forceGeomSyncRef = useRef<() => void>(() => {});
  // 拖宽时的补边画布（见几何同步里的 layoutShimmer）；平时 display:none。
  const shimmerRef = useRef<HTMLCanvasElement | null>(null);
  // 覆盖页（设置、计划任务等）打开时的页面替身：原生子窗口必须给 DOM 浮层让路，但不
  // 能凭空消失 —— 用一张真像素快照铺在面板位置。浮层的半透遮罩会把它压暗，
  // 效果就是普通应用「背景内容变暗冻结」的样子；窗口在浮层关闭后回来盖住它。
  //
  // **交接不能慢于让路，否则就是「点设置、网页闪一下」**：隐藏窗口发生在
  // 浮层挂载后的下一个 rAF，所以替身必须在那之前就已经「在 DOM 里且解码完成」。
  // 因此这里不用 React 状态控制 <img>（挂载要渲染、data URL 要异步解码，两段都
  // 追不上 IPC），而是常挂一张画布：预拍时就把 data URL 解码成 HTMLImageElement，
  // 浮层打开那一刻在 MutationObserver 回调里同步 drawImage + display 块 —— 与浮层
  // 同帧上屏，原生窗口随后（还要过 IPC）才隐藏，中间永远有一层像素在画。
  const ghostCanvasRef = useRef<HTMLCanvasElement | null>(null);
  // 已解码的备用快照（浮层打开时直接画它，零等待）。
  const ghostImgRef = useRef<HTMLImageElement | null>(null);
  // 「已经为矩形 R 拍过预快照」——尺寸变了（拖宽后钉住的窗口比面板窄，替身
  // 必须铺到最终宽度）才重拍，避免每次加载完成都白跑一趟 IPC。
  const ghostRectRef = useRef<string | null>(null);

  const onUrlChangeRef = useRef(onUrlChange);
  onUrlChangeRef.current = onUrlChange;

  // 「这一页正在加载」同样投影进 store：刷新图标在工具栏那一行，和这个组件不是同一
  // 个渲染树，各存一份布尔值会不同步。
  const setBusy = useCallback(
    (busy: boolean) =>
      useHelixStore.getState().setBrowserLoadingPageId(busy ? pageId : null),
    [pageId],
  );

  // ── "选取元素加入聊天" ─────────────────────────────────────────────────
  // 真页面在另一条原生窗口里，宿主拿不到它的 DOM，所以选取仍然走 page_fetch 快照 +
  // 同源 <iframe srcdoc>：继承父 origin，注入选择脚本，parent.postMessage 回传。
  // 代价是选取看到的仍是静态快照；好处是快照页没有脚本状态，选到的就是服务端 HTML 里
  // 的东西。进入选取时子窗口会hide（几何同步里判 pickMode）。
  //
  // 「哪一页在选取 / 在加载」存在 store 里而不是本地 state：工具栏是右侧栏为**当前
  // 激活的那条网页页**单独渲染的一行，和干活的 BrowserView 不是父子组件，两边各存
  // 一份布尔值就会出现「按钮亮着、页面没进选取」。这里只按 `id === 自己` 派生。
  const pickMode = useHelixStore((s) => s.browserPickPageId === pageId);
  const [pickSrcDoc, setPickSrcDoc] = useState<string | null>(null);
  const [pickError, setPickError] = useState("");
  const pickErrorTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pickedCountRef = useRef(0);
  const [pickedCount, setPickedCount] = useState(0);

  // 这一个 effect 拥有「进入/退出选取时这一页该是什么样」：退出就清掉快照与计数，
  // 进入就抓快照（抓不到则直接退出选取，而不是留一个空白页给用户点）。
  useEffect(() => {
    if (!pickMode) {
      setPickSrcDoc(null);
      setPickedCount(0);
      pickedCountRef.current = 0;
      return;
    }
    let cancelled = false;
    setPickError("");
    void (async () => {
      try {
        const res = (await invoke("page_fetch", { url: loadedRef.current })) as
          { html?: unknown } | null | undefined;
        if (!res || typeof res.html !== "string")
          throw new Error("fetch failed");
        if (!cancelled) setPickSrcDoc(res.html);
      } catch (e) {
        if (cancelled) return;
        useHelixStore.getState().setBrowserPickPageId(null);
        setPickError(`无法载入页面进行选取：${(e as { message?: string })?.message || e || "未知错误"}`);
        if (pickErrorTimer.current) clearTimeout(pickErrorTimer.current);
        pickErrorTimer.current = setTimeout(() => setPickError(""), 5000);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [pickMode]);

  const exitPick = () => useHelixStore.getState().setBrowserPickPageId(null);

  /** 让页面去这个 URL：子窗口已存在则复用（后端内部就是 navigate）。 */
  const applyUrl = useCallback(
    (u: string) => {
      loadedRef.current = u;
      appliedRef.current = u;
      setLoaded(u);
      if (!u) return;
      if (native) {
        setBusy(true);
        void call("browser_webview_open", { url: u })
          // 窗口真正建好之后强制重推几何：在此之前发出的 set_rect 要么拿
          // 「窗口不存在」失败、要么是在面板还没展开时判出的 visible=false，
          // 两者都会让窗口停在「1x1 + 屏幕外 + hidden」。不等这一次唤醒，
          // 就只能靠拖一下侧栏改变几何 key 才显示。
          .then(() => forceGeomSyncRef.current())
          .catch((e: unknown) => {
            setBusy(false);
            setError(String((e as { message?: string })?.message ?? e ?? "无法打开浏览器视图"));
          });
      }
    },
    [native, call, setBusy],
  );

  // 受控 `url` 变化（点消息里的链接、切换页面）→ 加载。
  useEffect(() => {
    const u = cleanUrl(url);
    if (u && u !== appliedRef.current) applyUrl(u);
  }, [url, applyUrl]);

  // 几何同步 + 显隐。面板矩形是唯一真相：尺寸变了、面板被收起、被浮层盖住、进入
  // 元素选取，都只在这里判定并推给后端。
  //
  // 触发方式是**事件驱动 + rAF 合并**，不是轮询（历史见 SYNC_FALLBACK_MS 注释）：
  // 尺寸看 ResizeObserver，遮挡看 body 浮层增删（MutationObserver），位置看滚动与
  // 窗口变化，1.5s 只做兜底。rAF 保证一帧最多推一次 —— 一次 React 渲染之后绝不会
  // 连发一串强制 layout，这正是「点一下右侧栏就卡死」的正反馈断点。
  useEffect(() => {
    if (!native) return;

    // 藏起来的页：推一次「不可见」让原生子窗口立刻让路，然后彻底停手。
    // 不推这一下会出现「切到「更改」面，网页还浮在上面」。
    if (!active) {
      forceGeomSyncRef.current = () => {};
      const off = requestAnimationFrame(() => {
        const node = contentRef.current;
        if (!node || !loadedRef.current) return;
        const r = node.getBoundingClientRect();
        void call("browser_webview_set_rect", {
          x: r.left,
          y: r.top,
          w: r.width,
          h: r.height,
          dpr: window.devicePixelRatio || 1,
          visible: false,
        }).catch(() => {});
      });
      return () => cancelAnimationFrame(off);
    }

    let lastKey = "";
    let lastOccluded = false;
    let lastRect: DOMRect | null = null;
    let frame = 0;
    // ── 拖宽 shimmer：拖拽开始时钉住面板左缘（= 网页可见区左缘），之后面板变宽
    // 露出的左条落在钉住的子窗口之外，只能由 DOM 画。用拖拽开始时拍的那张真页面
    // 快照把左缘几像素横向拉伸填进去（Chrome 窗口缩放同款），边缘就一直跟手；
    // 快照还在路上/拍失败时露侧栏底色（不是白板）。松手后子窗口盖回整块面板，
    // 画布被盖住也无所谓，下一轮直接隐藏。
    let dragging = false;
    let pinLeftCss = 0;
    let snapImg: HTMLImageElement | null = null;
    // 拖完补拍的延时器（同一时刻只挂一个：连续拖拽时后者作废前者）。
    let recaptureTimer: ReturnType<typeof setTimeout> | undefined;

    const layoutShimmer = (r: DOMRect) => {
      const cv = shimmerRef.current;
      if (!cv) return;
      const stripW = snapImg ? Math.max(0, pinLeftCss - r.left) : 0;
      // 多画 3px 压到窗口接缝下：原生窗口永远在 DOM 之上，重叠部分被盖住，
      // 接缝处就不会漏出亚像素的侧栏底色细线。
      const w = stripW > 0.5 ? stripW + 3 : 0;
      if (w <= 0) {
        if (cv.style.display !== "none") cv.style.display = "none";
        return;
      }
      const dpr = window.devicePixelRatio || 1;
      const pw = Math.round(w * dpr);
      const ph = Math.round(r.height * dpr);
      if (cv.width !== pw || cv.height !== ph) {
        cv.width = pw;
        cv.height = ph;
      }
      cv.style.display = "";
      cv.style.width = `${w}px`;
      cv.style.height = `${r.height}px`;
      const ctx = cv.getContext("2d");
      if (!ctx || !snapImg) return;
      // 取快照最左 6px 竖条横向拉伸：新露出的区域在网页布局的**左边**，连续的
      // 内容就长在那条边上。
      ctx.drawImage(snapImg, 0, 0, 6, snapImg.naturalHeight, 0, 0, pw, ph);
    };

    // 遮挡候选（body 直属浮层）与「遮挡结论是否还新鲜」。两者都只在浮层增删或
    // 面板几何变化时重算，而不是每个 tick 重扫一遍 body。
    let occluders: HTMLElement[] | null = null;
    let occlusionDirty = true;

    const push = () => {
      frame = 0;
      const node = contentRef.current;
      if (!node) return;
      // 还没打开任何页面时后端没有子窗口，推几何只会拿到「页面不存在」，白跑一趟 IPC。
      if (!loadedRef.current) return;
      const r = node.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const sized = r.width >= 1 && r.height >= 1;

      let occluded = false;
      // 拖分隔条期间：网页不能逐帧 resize（每帧都让真网页重排+重绘，大页面
      // 跟不上，就是「白色网页比侧栏慢半拍」），也不能隐藏（用户要看见网页）。
      // resizing 透传给后端：钉住矩形（重排仅此一次），逐帧只改裁剪区域
      // （SetWindowRgn，窗口管理器级、与 DOM 同帧）；变宽露出的左条由下面的
      // shimmer 画布补边。
      const resizing = document.body.hasAttribute("data-helix-resizing");
      if (resizing && !dragging) {
        dragging = true;
        pinLeftCss = r.left;
        snapImg = null;
        // CapturePreview 拍的是合成后的真像素，但它是异步的（发出即返回、结果走
        // 事件）：拍好前 shimmer 保持隐藏，露的是同帧的侧栏底色，绝不会闪白板。
        void capturePagePng(pageId)
          .then((dataUrl) => {
            const img = new Image();
            img.onload = () => {
              snapImg = img;
              if (dragging && contentRef.current)
                layoutShimmer(contentRef.current.getBoundingClientRect());
            };
            img.src = dataUrl;
          })
          .catch(() => {});
      } else if (!resizing && dragging) {
        dragging = false;
        snapImg = null;
        if (shimmerRef.current) shimmerRef.current.style.display = "none";
        // 拖完补拍替身：旧快照宽度不对（钉住时的），铺到新面板上会拉伸。页面
        // 刚收到最终 resize，等它重排完再拍 —— 300ms 经验值，拍早了也只是图旧。
        clearTimeout(recaptureTimer);
        recaptureTimer = setTimeout(() => prepareGhost(true), 300);
      }
      if (dragging) layoutShimmer(r);
      if (sized && !pickMode && !resizing) {
        const moved =
          !lastRect ||
          Math.abs(lastRect.left - r.left) > 0.5 ||
          Math.abs(lastRect.top - r.top) > 0.5 ||
          Math.abs(lastRect.width - r.width) > 0.5 ||
          Math.abs(lastRect.height - r.height) > 0.5;
        if (moved || occlusionDirty) {
          // 5 次 elementFromPoint 是这里最贵的一步，只在几何/浮层真的变了时做。
          if (!occluders) occluders = collectOccluders();
          occluded = isOccluded(node, r, occluders);
          occlusionDirty = false;
        } else {
          occluded = lastOccluded;
        }
      }
      lastRect = r;
      lastOccluded = occluded;

      const visible =
        sized &&
        !pickMode &&
        !occluded &&
        // 覆盖页（设置/计划任务/定制…）打开 = 全屏盖住主区，网页必须让路。
        // 它们不 portal 到 body，五点采样采不到（子窗口反而盖在它们上面），
        // 所以靠 helix-layout 标的 data-helix-overlay 判定；下面的 MutationObserver
        // 监听这个属性，开/关都会唤醒一次 push。
        !document.body.hasAttribute("data-helix-overlay");
      const key = `${Math.round(r.left)}|${Math.round(r.top)}|${Math.round(
        r.width,
      )}|${Math.round(r.height)}|${visible ? 1 : 0}|${resizing ? 1 : 0}|${dpr}`;
      if (key === lastKey) return;
      lastKey = key;
      void call("browser_webview_set_rect", {
        x: r.left,
        y: r.top,
        w: r.width,
        h: r.height,
        dpr,
        visible,
        resizing,
      }).catch((e: unknown) => {
        // 窗口此刻还不存在（open 的 IPC 还在路上）或已被关掉：不要把这次意图当成
        // 已经落地，否则脏检查键会永远停在「已同步」，子窗口留在屏幕外不显示。
        lastKey = "";
        setError(
          `浏览器视图对齐失败：${String((e as { message?: string })?.message ?? e)}`,
        );
      });
    };

    // force=true：连遮挡结论一起作废重算。遮挡结论缓存在 lastOccluded 里，
    // 而让它失效的 MutationObserver 只观察 body 直属节点/属性 ——浮层（toast、
    // 下拉、命令面板）都渲染在 #root 内部，它们消失时 MO 收不到通知。于是
    // 「打开瞬间被浮层判为遮挡」会永久粘住 visible=false，只有拖拽改变几何
    // key（或 resizing=true 跳过遮挡判定）才把窗口唤回来。兜底 tick 强制重算
    // 后最多 1.5s 自愈。
    const schedule = (force = false) => {
      if (force) {
        occluders = null;
        occlusionDirty = true;
      }
      if (frame) return;
      frame = requestAnimationFrame(push);
    };

    // body 直属节点增删（portal 浮层挂载/卸载）或它们的 class/style 变化 → 遮挡
    // 候选与结论都失效。tooltip 这类 pointer-events:none 的仍会被 childList 打到，
    // 但它进不了候选集合，最终 key 不变、不会发 IPC。
    const invalidate = () => {
      occluders = null;
      occlusionDirty = true;
      schedule();
    };
    // data-helix-resizing：拖分隔条的起/停都靠它唤醒一次 push（开始 → 隐藏子窗口，
    // 结束 → 按最终矩形重新对齐显示）。
    const mo = new MutationObserver(invalidate);
    mo.observe(document.body, {
      childList: true,
      attributes: true,
      attributeFilter: [
        "class",
        "style",
        "hidden",
        "data-helix-resizing",
        "data-helix-overlay",
      ],
      subtree: false,
    });

    // 不能把 schedule 直接交给 ResizeObserver：它会收到 (entries, observer)，
    // truthy 的 entries 会被当成 force=true。
    const ro = new ResizeObserver(() => schedule());
    if (contentRef.current) ro.observe(contentRef.current);

    const onWindowChange = () => schedule();
    window.addEventListener("resize", onWindowChange);
    // 捕获阶段拿所有滚动容器（不带它，面板跟着外层滚动移位时子窗口会「橡皮筋」）。
    document.addEventListener("scroll", onWindowChange, {
      capture: true,
      passive: true,
    });
    const fallback = setInterval(() => schedule(true), SYNC_FALLBACK_MS);
    // open 回执落地时强制把窗口摆出来一次（见 applyUrl 的 .then）。为什么不能
    // 只靠 schedule(true) 重算遮挡：重算后 occluded 若仍判 true，key 里的 visible
    // 位不变 → 被 `key === lastKey` 短路 → 一条 IPC 都不发，窗口永远停在 1x1
    // hidden（诊断日志实测：open 之后再无任何正常 set_rect）。open 本身就是
    // 「明确要打开这一页」，这里直接按面板矩形推一次 visible:true 保证它出现；
    // 真浮层的让路交给后续 MO + 常规 push —— isOccluded 已收紧，不会再拿
    // 内容区上方的透明布局层当浮层。
    forceGeomSyncRef.current = () => {
      const node = contentRef.current;
      if (!node || !loadedRef.current) return;
      const r = node.getBoundingClientRect();
      if (r.width >= 1 && r.height >= 1) {
        void call("browser_webview_set_rect", {
          x: r.left,
          y: r.top,
          w: r.width,
          h: r.height,
          dpr: window.devicePixelRatio || 1,
          visible: true,
          resizing: false,
        }).catch(() => {});
      }
      // 顺带让常规同步重算遮挡，处理真浮层的让路。
      occluders = null;
      occlusionDirty = true;
      schedule();
    };
    schedule();

    return () => {
      if (frame) cancelAnimationFrame(frame);
      clearTimeout(recaptureTimer);
      forceGeomSyncRef.current = () => {};
      mo.disconnect();
      ro.disconnect();
      window.removeEventListener("resize", onWindowChange);
      document.removeEventListener("scroll", onWindowChange, true);
      clearInterval(fallback);
    };
  }, [native, call, pickMode, active]);

  // 页面关闭（组件卸载）→ 销毁子窗口。
  useEffect(() => {
    return () => {
      if (native) void call("browser_webview_close").catch(() => {});
    };
  }, [native, call]);

  // 预拍替身快照：页面**加载完成**且本页正显示时拍一张存进 ref。加载途中拍
  // 到的会是半白页，所以跟 busy 走；导航一开始就丢弃旧图（URL 都换了，替身
  // 再像也不能拿上一页冒充）。矩形变化（面板被拖过）也算「需要重拍」。
  const pageBusy = useHelixStore((s) => s.browserLoadingPageId === pageId);
  useEffect(() => {
    // 新导航（含刷新）：旧的冻结帧作废，替身画布也擦干净（URL 都换了，替身
    // 再像也不能拿上一页冒充；浮层开着时碰到导航是罕见路径，露底色可接受）。
    ghostImgRef.current = null;
    ghostRectRef.current = null;
    const cv = ghostCanvasRef.current;
    if (cv) {
      cv.style.display = "none";
      const ctx = cv.getContext("2d");
      ctx?.clearRect(0, 0, cv.width, cv.height);
    }
  }, [loaded]);

  // 预拍 + 预解码：页面**加载完成**且本页正显示时拍一张，并把它解码成
  // HTMLImageElement 存好。加载途中拍到的会是半白页，所以跟 busy 走；矩形变化
  // （面板被拖过）也算「需要重拍」：旧图宽度不对，铺出来会拉伸。
  const prepareGhost = useCallback(
    (force: boolean) => {
      if (!native || !active || pickMode || pageBusy) return;
      if (!loadedRef.current) return;
      const node = contentRef.current;
      if (!node) return;
      const r = node.getBoundingClientRect();
      if (r.width < 1 || r.height < 1) return;
      const rectKey = `${Math.round(r.left)}|${Math.round(r.width)}|${Math.round(
        r.height,
      )}`;
      if (!force && ghostRectRef.current === rectKey && ghostImgRef.current)
        return;
      ghostRectRef.current = rectKey;
      void capturePagePng(pageId)
        .then((u) => {
          const img = new Image();
          // 解码完成才算备好：浮层打开时 drawImage 不会再触发同步解码卡顿。
          img.onload = () => {
            if (ghostRectRef.current !== rectKey) return;
            ghostImgRef.current = img;
            // 浮层已经开着（预拍晚于浮层打开）→ 补画一次。
            paintGhost();
          };
          img.src = u;
        })
        .catch(() => {
          if (ghostRectRef.current === rectKey) ghostRectRef.current = null;
        });
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [native, active, pickMode, pageBusy, pageId],
  );

  // 把已解码的备用快照画进替身画布并显示。幂等：反复调用只会重画同一片像素，
  // 窗口盖在上面时看不见，无副作用。
  const paintGhost = () => {
    const cv = ghostCanvasRef.current;
    const img = ghostImgRef.current;
    const node = contentRef.current;
    if (!cv || !img || !node) return;
    const r = node.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return;
    const dpr = window.devicePixelRatio || 1;
    const pw = Math.round(r.width * dpr);
    const ph = Math.round(r.height * dpr);
    if (cv.width !== pw || cv.height !== ph) {
      cv.width = pw;
      cv.height = ph;
    }
    cv.style.width = `${r.width}px`;
    cv.style.height = `${r.height}px`;
    cv.style.display = "";
    cv.getContext("2d")?.drawImage(img, 0, 0, pw, ph);
  };

  useEffect(() => {
    prepareGhost(false);
  }, [prepareGhost, loaded, pageBusy]);

  // 覆盖页开关 → 替身上桌。**这里只画不拍**：图在浮层打开前就备好了（见上面
  // 的预拍），MutationObserver 回调和浮层挂载在同一帧里同步画好，原生窗口要等
  // 下一个 rAF + IPC 才隐藏 —— 像素层先就位、后交接，所以不闪。
  useEffect(() => {
    if (!native) return;
    let alive = true;
    const sync = () => {
      if (!document.body.hasAttribute("data-helix-overlay")) {
        // 浮层关闭：窗口几毫秒后回来盖住画布，不需要（也不应该）在这里藏它
        // ——提前藏就是「窗口还没回来、先露底色」的反向闪。
        return;
      }
      if (!active || pickMode) return;
      if (ghostImgRef.current) {
        paintGhost();
        return;
      }
      // 没备图（刚开页就点浮层、或上一次拍失败）：现拍现补，补到前露的是
      // 同帧的侧栏底色 —— 这条罕见路径只多不差。
      ghostRectRef.current = null;
      void capturePagePng(pageId)
        .then((u) => {
          if (!alive) return;
          const img = new Image();
          img.onload = () => {
            if (!alive) return;
            ghostImgRef.current = img;
            if (document.body.hasAttribute("data-helix-overlay")) paintGhost();
          };
          img.src = u;
        })
        .catch(() => {});
    };
    sync();
    const mo = new MutationObserver(sync);
    mo.observe(document.body, {
      attributes: true,
      attributeFilter: ["data-helix-overlay"],
      subtree: false,
    });
    return () => {
      alive = false;
      mo.disconnect();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [native, active, pickMode, pageId]);

  // 子窗口的导航事件 → 地址栏跟随。外部页面拿不到 Tauri IPC（capabilities 只信任
  // 应用 origin），不能自己上报，所以后端的 on_page_load 是唯一 URL 来源。
  useEffect(() => {
    if (!native) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void listen<{ page: string; url: string; started: boolean }>(
      "helix:browser-nav",
      (e) => {
        const d = e.payload;
        if (!d || d.page !== pageId) return;
        if (d.started) {
          setBusy(true);
          return;
        }
        setBusy(false);
        setError("");
        appliedRef.current = d.url;
        loadedRef.current = d.url;
        setLoaded(d.url);
        onUrlChangeRef.current(d.url);
      },
    ).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [native, pageId, setBusy]);

  // 接收选取结果 → 注入聊天输入框 → 保持选取模式，可以连续点选。
  useEffect(() => {
    const onMsg = (e: MessageEvent) => {
      const data = e?.data;
      if (!data || typeof data !== "object") return;
      if (data.type === "HELIX_PICKED") {
        const info = data.info || {};
        const text = String(info.text || "").trim();
        const link = String(info.href || info.src || "").trim();
        if (link) {
          // 链接不再以纯文本塞进输入框（多个会拥挤），改为底部"网页链接"卡片
          useHelixStore.getState().addLinkAttachment({
            id: `link-${Date.now()}-${Math.random().toString(36).slice(2, 7)}`,
            url: link,
            title: text.slice(0, 80) || "",
          });
          pickedCountRef.current += 1;
          const n = pickedCountRef.current;
          setPickedCount(n);
          useHelixStore.getState().showToast({
            type: "info",
            title: `已添加 ${n} 个网页链接`,
            duration: 1200,
          });
        }
      } else if (data.type === "HELIX_PICKED_CANCEL") {
        exitPick();
      }
    };
    window.addEventListener("message", onMsg);
    return () => window.removeEventListener("message", onMsg);
  }, []);

  // Esc 退出选择模式
  useEffect(() => {
    if (!pickMode) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") exitPick();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [pickMode]);

  return (
    <div className="flex-1 min-h-0 flex flex-col">
      {/* Content：原生子窗口精确盖在这块矩形上，所以这里的 DOM 只在窗口让路时才看得见 */}
      {/* 这里**不涂背景**：侧栏的可见底色只由面板根 `.helix-sidebar-right` 提供
          （全局背景图激活时它是 88% 蒙罩）。以前涂 bg-card 会在那块玻璃上贴出一
          块实色，子窗口一让位就看见「网页区比上面几条工具条更白」。 */}
      <div ref={contentRef} className="flex-1 min-h-0 relative">
        {/* 覆盖页打开中：真窗口已让路，这里铺它的冻结替身（见 ghostCanvasRef
            注释）。常挂 + display:none 起步：预拍解码好的图在浮层挂载同一帧画
            上去，不需要等 React 渲染 —— 这就是「不闪」的前提。 */}
        <canvas
          ref={ghostCanvasRef}
          className="absolute inset-0 pointer-events-none select-none"
          style={{ display: "none" }}
        />
        {/* 拖宽补边条：钉住的子窗口盖在 pinLeft 右边，这里只负责它左边新露出的
            那条；原生窗口永远浮在 DOM 之上，所以它只在窗口外可见，不需要和
            窗口对齐——多出的 3px 自然被窗口盖住。 */}
        <canvas
          ref={shimmerRef}
          className="absolute left-0 top-0 pointer-events-none"
          style={{ display: "none" }}
        />
        {pickMode ? (
          <iframe
            srcDoc={pickSrcDoc ?? undefined}
            onLoad={(e) => {
              const doc = (e.currentTarget as HTMLIFrameElement)
                .contentDocument;
              if (doc) injectPickScript(doc);
            }}
            className="w-full h-full border-0"
            sandbox="allow-scripts allow-same-origin allow-forms allow-popups"
          />
        ) : native ? (
          !loaded && (
            <div className="absolute inset-0 flex items-center justify-center text-[calc(var(--helix-transcript-size)*0.8571)] text-muted-foreground/40 pointer-events-none">
              点击消息中的链接以预览
            </div>
          )
        ) : (
          <iframe
            src={loaded || undefined}
            className="w-full h-full border-0"
            sandbox="allow-scripts allow-same-origin allow-forms allow-popups"
          />
        )}
        {pickMode && (
          <div className="absolute top-2 right-2 z-10 px-2 py-0.5 text-[calc(var(--helix-transcript-size)*0.7143)] text-muted-foreground bg-card/80 rounded pointer-events-none">
            选取中 · 已添加 {pickedCount} 个 · Esc 退出
          </div>
        )}
        {pickError && (
          <div className="absolute inset-x-0 top-0 z-10 px-3 py-1.5 text-[calc(var(--helix-transcript-size)*0.7857)] text-red-500 bg-red-50/90 border-b border-red-100">
            {pickError}
          </div>
        )}
        {error && (
          <div className="absolute inset-x-0 top-0 z-10 px-3 py-1.5 text-[calc(var(--helix-transcript-size)*0.7857)] text-red-500 bg-red-50/90 border-b border-red-100">
            {error}
          </div>
        )}
      </div>
    </div>
  );
}
