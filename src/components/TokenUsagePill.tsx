import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Coins } from 'lucide-react';
import { animatePopoverEnter, animatePopoverExit, cancelAnimations, finishAnimations, usePresence } from '../motion';
import { formatTokenCompact, formatTokenExact, usageBarSegments, type NormalizedUsage } from '../usage';

export interface TokenUsagePillProps {
  usage: NormalizedUsage;
  toolCalls?: number;
  model?: string;
  prefix?: string;
  live?: boolean;
}

interface PopoverPos {
  left: number;
  top?: number;
  bottom?: number;
}

const POP_WIDTH = 252;
const ESTIMATED_HEIGHT = 204;

function computePosition(rect: DOMRect): PopoverPos {
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const left = Math.max(8, Math.min(rect.left, vw - POP_WIDTH - 8));
  const preferAbove = rect.bottom + ESTIMATED_HEIGHT + 12 > vh && rect.top > ESTIMATED_HEIGHT + 16;
  if (preferAbove) {
    return { left, bottom: Math.max(8, vh - rect.top + 6) };
  }
  return { left, top: Math.max(8, rect.bottom + 6) };
}

/**
 * 任务 Token 用量胶囊 + 渐进披露明细浮层（移植自 Collate TokenUsagePill）：
 * - 默认态仅显示紧凑总量（如 18.4k tokens），避免打断阅读；
 * - 悬停、点击或键盘聚焦时通过 Portal 弹出明细卡，展示输入/缓存/输出/推理构成、工具调用次数与模型名。
 */
export function TokenUsagePill({ usage, toolCalls, model, prefix, live = false }: TokenUsagePillProps) {
  const popId = useId();
  const btnRef = useRef<HTMLButtonElement>(null);
  const popRef = useRef<HTMLDivElement>(null);
  const showTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hideTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [open, setOpen] = useState(false);
  const [pinned, setPinned] = useState(false);
  const [pos, setPos] = useState<PopoverPos>({ left: 8, top: 8 });
  const posBottomRef = useRef<number | undefined>(undefined);
  posBottomRef.current = pos.bottom;
  const animsRef = useRef<Animation[]>([]);
  const genRef = useRef(0);
  const { mounted, finishExit } = usePresence(open, 220);

  const clearTimers = useCallback(() => {
    if (showTimerRef.current) {
      clearTimeout(showTimerRef.current);
      showTimerRef.current = null;
    }
    if (hideTimerRef.current) {
      clearTimeout(hideTimerRef.current);
      hideTimerRef.current = null;
    }
  }, []);

  const syncPosition = useCallback(() => {
    const el = btnRef.current;
    if (!el) return;
    setPos(computePosition(el.getBoundingClientRect()));
  }, []);

  const closeAll = useCallback(() => {
    clearTimers();
    setPinned(false);
    setOpen(false);
  }, [clearTimers]);

  const scheduleShow = useCallback(() => {
    if (hideTimerRef.current) {
      clearTimeout(hideTimerRef.current);
      hideTimerRef.current = null;
    }
    if (open) {
      syncPosition();
      return;
    }
    if (showTimerRef.current) clearTimeout(showTimerRef.current);
    showTimerRef.current = setTimeout(() => {
      showTimerRef.current = null;
      syncPosition();
      setOpen(true);
    }, 80);
  }, [open, syncPosition]);

  const scheduleHide = useCallback(() => {
    if (pinned) return;
    if (showTimerRef.current) {
      clearTimeout(showTimerRef.current);
      showTimerRef.current = null;
    }
    if (hideTimerRef.current) clearTimeout(hideTimerRef.current);
    hideTimerRef.current = setTimeout(() => {
      hideTimerRef.current = null;
      setOpen(false);
    }, 160);
  }, [pinned]);

  const cancelHide = useCallback(() => {
    if (hideTimerRef.current) {
      clearTimeout(hideTimerRef.current);
      hideTimerRef.current = null;
    }
  }, []);

  useEffect(() => clearTimers, [clearTimers]);

  useLayoutEffect(() => {
    if (!mounted) return;
    const pop = popRef.current;
    if (!pop) return;
    const myGen = ++genRef.current;
    cancelAnimations(animsRef.current);
    const originY = posBottomRef.current !== undefined ? 5 : -5;
    if (open) {
      animsRef.current = animatePopoverEnter(pop, { originX: -3, originY, duration: 200 });
    } else {
      const anims = animatePopoverExit(pop, { originX: -3, originY, duration: 155 });
      animsRef.current = anims;
      if (anims.length === 0) {
        finishExit();
      } else {
        void finishAnimations(anims).then(() => {
          if (genRef.current === myGen) finishExit();
        });
      }
    }
    return () => {
      if (!open) cancelAnimations(animsRef.current);
    };
  }, [open, mounted, finishExit]);

  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Node;
      if (btnRef.current?.contains(target) || popRef.current?.contains(target)) return;
      closeAll();
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.stopPropagation();
        closeAll();
        btnRef.current?.focus();
      }
    };
    const onScroll = (event: Event) => {
      const btn = btnRef.current;
      if (!btn) return;
      const target = event.target;
      const isAncestorScroll =
        target === document || target === window || (target instanceof Node && target.contains(btn));
      if (!isAncestorScroll) return;
      if (pinned) {
        const rect = btn.getBoundingClientRect();
        const clipRect = target instanceof Element ? target.getBoundingClientRect() : null;
        const clipTop = clipRect ? Math.max(0, clipRect.top) : 0;
        const clipBottom = clipRect ? Math.min(window.innerHeight, clipRect.bottom) : window.innerHeight;
        const clipLeft = clipRect ? Math.max(0, clipRect.left) : 0;
        const clipRight = clipRect ? Math.min(window.innerWidth, clipRect.right) : window.innerWidth;
        if (rect.bottom <= clipTop || rect.top >= clipBottom || rect.right <= clipLeft || rect.left >= clipRight) {
          closeAll();
        } else {
          setPos(computePosition(rect));
        }
      } else {
        closeAll();
      }
    };
    const onResize = () => {
      if (pinned) syncPosition();
      else closeAll();
    };
    document.addEventListener('pointerdown', onPointerDown);
    document.addEventListener('keydown', onKeyDown);
    window.addEventListener('scroll', onScroll, true);
    window.addEventListener('resize', onResize);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      document.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('resize', onResize);
    };
  }, [open, pinned, closeAll, syncPosition]);

  const segments = usageBarSegments(usage);
  const hasSplit = usage.inputTokens > 0 || usage.outputTokens > 0;
  const unsplitTokens = hasSplit ? Math.max(0, usage.totalTokens - (usage.inputTokens + usage.outputTokens)) : 0;
  const cachePct =
    usage.cachedInputTokens && usage.inputTokens > 0
      ? Math.round((usage.cachedInputTokens / usage.inputTokens) * 100)
      : 0;
  const hasFooter = Boolean(live || (toolCalls && toolCalls > 0) || model);
  const compactLabel = `${prefix ? `${prefix} ` : ''}${formatTokenCompact(usage.totalTokens)} tokens`;
  const exactTotal = formatTokenExact(usage.totalTokens);

  return (
    <>
      <button
        ref={btnRef}
        type="button"
        className={`proj-pill mono usage-pill${open ? ' open' : ''}${live ? ' is-live' : ''}`}
        aria-expanded={open}
        aria-controls={open ? popId : undefined}
        aria-label={live ? `当前累计用量 ${exactTotal} tokens` : `任务累计用量 ${exactTotal} tokens`}
        onMouseEnter={scheduleShow}
        onMouseLeave={scheduleHide}
        onFocus={() => {
          clearTimers();
          syncPosition();
          setOpen(true);
        }}
        onBlur={(event) => {
          const next = event.relatedTarget as Node | null;
          if (!pinned && (!next || !popRef.current?.contains(next))) {
            setOpen(false);
          }
        }}
        onClick={(event) => {
          event.stopPropagation();
          clearTimers();
          if (pinned) {
            setPinned(false);
            setOpen(false);
          } else {
            syncPosition();
            setPinned(true);
            setOpen(true);
          }
        }}
      >
        <Coins size={11} aria-hidden="true" />
        <span>{compactLabel}</span>
      </button>
      {mounted &&
        createPortal(
          <div
            ref={popRef}
            id={popId}
            role="dialog"
            aria-label={live ? '当前累计用量明细' : '任务累计用量明细'}
            className="usage-pop js-motion"
            inert={!open}
            data-placement={pos.bottom !== undefined ? 'top' : 'bottom'}
            style={{
              left: pos.left,
              width: POP_WIDTH,
              ...(pos.top !== undefined ? { top: pos.top } : {}),
              ...(pos.bottom !== undefined ? { bottom: pos.bottom } : {}),
            }}
            onMouseEnter={cancelHide}
            onMouseLeave={scheduleHide}
            onClick={(event) => event.stopPropagation()}
          >
            <div className="usage-pop-head">
              <span>{live ? '当前累计用量' : '任务累计用量'}</span>
              <strong className="mono usage-pop-total">{exactTotal}</strong>
            </div>
            <div className="usage-pop-body">
              {segments && (
                <div className="usage-bar" aria-hidden="true">
                  {segments.uncachedInputPct > 0 && (
                    <span className="usage-bar-seg input" style={{ width: `${segments.uncachedInputPct}%` }} />
                  )}
                  {segments.cachedInputPct > 0 && (
                    <span className="usage-bar-seg cached" style={{ width: `${segments.cachedInputPct}%` }} />
                  )}
                  {segments.outputPct > 0 && (
                    <span className="usage-bar-seg output" style={{ width: `${segments.outputPct}%` }} />
                  )}
                  {segments.unsplitPct > 0 && (
                    <span className="usage-bar-seg unsplit" style={{ width: `${segments.unsplitPct}%` }} />
                  )}
                </div>
              )}
              {hasSplit ? (
                <div className="usage-rows">
                  <div className="usage-row">
                    <span className="usage-label">
                      <span className="usage-dot input" aria-hidden="true" />
                      输入 Input
                    </span>
                    <span className="mono usage-val">{formatTokenExact(usage.inputTokens)}</span>
                  </div>
                  {usage.cachedInputTokens !== undefined && usage.cachedInputTokens > 0 && (
                    <div className="usage-row sub">
                      <span className="usage-label">
                        <span className="usage-dot cached" aria-hidden="true" />
                        缓存命中
                      </span>
                      <span className="mono usage-val">
                        {cachePct > 0 ? `${cachePct}% · ` : ''}
                        {formatTokenExact(usage.cachedInputTokens)}
                      </span>
                    </div>
                  )}
                  <div className="usage-row">
                    <span className="usage-label">
                      <span className="usage-dot output" aria-hidden="true" />
                      输出 Output
                    </span>
                    <span className="mono usage-val">{formatTokenExact(usage.outputTokens)}</span>
                  </div>
                  {usage.reasoningTokens !== undefined && usage.reasoningTokens > 0 && (
                    <div className="usage-row sub">
                      <span className="usage-label">↳ 推理思考</span>
                      <span className="mono usage-val">{formatTokenExact(usage.reasoningTokens)}</span>
                    </div>
                  )}
                  {unsplitTokens > 0 && (
                    <div className="usage-row">
                      <span className="usage-label">
                        <span className="usage-dot unsplit" aria-hidden="true" />
                        未拆分用量
                      </span>
                      <span className="mono usage-val">{formatTokenExact(unsplitTokens)}</span>
                    </div>
                  )}
                </div>
              ) : (
                <p className="usage-pop-note">模型服务未返回输入 / 输出拆分明细</p>
              )}
            </div>
            {hasFooter && (
              <div className="usage-pop-foot">
                {toolCalls !== undefined && toolCalls > 0 && (
                  <div className="usage-row meta">
                    <span className="usage-label">工具调用</span>
                    <span className="mono usage-val">{toolCalls} 次</span>
                  </div>
                )}
                {model && (
                  <div className="usage-row meta">
                    <span className="usage-label">模型</span>
                    <span className="mono usage-val usage-pop-model" title={model}>
                      {model}
                    </span>
                  </div>
                )}
                {live && <div className="usage-pop-live-note">按已完成轮次实时累计</div>}
              </div>
            )}
          </div>,
          document.body,
        )}
    </>
  );
}
