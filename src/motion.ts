import { useCallback, useEffect, useRef, useState } from 'react';

export const MOTION_EASE = 'cubic-bezier(0.32, 0.72, 0, 1)';
export const REDUCED_FADE_MS = 150;

export interface RectSnapshot {
  left: number;
  top: number;
  right: number;
  bottom: number;
  width: number;
  height: number;
}

export interface TriggerOrigin {
  element: HTMLElement | null;
  rect: RectSnapshot;
  timestamp: number;
  viaKeyboard: boolean;
}

export interface FlipOriginDelta {
  dx: number;
  dy: number;
  sx: number;
  sy: number;
}

export interface FloatingMenuLayout {
  left: number;
  top?: number;
  bottom?: number;
  width?: number;
  minWidth: number;
  maxWidth: number;
  maxHeight: number;
  placement: 'bottom' | 'top';
  alignRight: boolean;
  transformOrigin: string;
}

export function prefersReducedMotion(): boolean {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return false;
  return window.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

export function motionDuration(ms: number, viaKeyboard = false): number {
  if (prefersReducedMotion()) return REDUCED_FADE_MS;
  return Math.max(80, Math.round(ms * (viaKeyboard ? 0.75 : 1)));
}

export function snapshotRect(
  rect: Pick<DOMRect, 'left' | 'top' | 'right' | 'bottom' | 'width' | 'height'>,
): RectSnapshot {
  return {
    left: rect.left,
    top: rect.top,
    right: rect.right,
    bottom: rect.bottom,
    width: rect.width,
    height: rect.height,
  };
}

export function computeFlipOriginDelta(
  source: Pick<RectSnapshot, 'left' | 'top' | 'width' | 'height'>,
  target: Pick<RectSnapshot, 'left' | 'top' | 'width' | 'height'>,
  minScale = 0.16,
): FlipOriginDelta {
  const safeTargetW = Math.max(1, target.width);
  const safeTargetH = Math.max(1, target.height);
  const dx = source.left + source.width / 2 - (target.left + safeTargetW / 2);
  const dy = source.top + source.height / 2 - (target.top + safeTargetH / 2);
  const sx = Math.max(minScale, Math.min(1, source.width / safeTargetW));
  const sy = Math.max(minScale, Math.min(1, source.height / safeTargetH));
  return { dx, dy, sx, sy };
}

export function safeAnimate(
  el: Element | null | undefined,
  keyframes: Keyframe[] | PropertyIndexedKeyframes,
  options: KeyframeAnimationOptions,
): Animation | null {
  if (!el || typeof (el as HTMLElement).animate !== 'function') return null;
  try {
    return (el as HTMLElement).animate(keyframes, options);
  } catch {
    return null;
  }
}

export function cancelAnimations(anims: ReadonlyArray<Animation | null | undefined>): void {
  for (const anim of anims) {
    try {
      anim?.cancel();
    } catch {
      /* 忽略已终止的动画异常 */
    }
  }
}

export function finishAnimations(anims: ReadonlyArray<Animation | null | undefined>): Promise<boolean> {
  const active = anims.filter((a): a is Animation => Boolean(a));
  if (active.length === 0) return Promise.resolve(true);
  return Promise.all(active.map((a) => a.finished)).then(
    () => true,
    () => false,
  );
}

/* =========================================================================
   全局交互来源追踪（移植自 Collate）：
   在 macOS WKWebView 中点击按钮不会更新 activeElement，
   通过被动事件记录最近一次点击/键盘触发的控件矩形，供弹窗展开与键盘提速使用。
   ========================================================================= */

const INTERACTIVE_SELECTOR = 'button, a, [role="button"], [role="menuitem"], [role="option"], [role="tab"], [tabindex]';

let lastOrigin: TriggerOrigin | null = null;
let lastInputModality: 'pointer' | 'keyboard' = 'pointer';
let lastKeyboardAt = 0;
let trackerInstalled = false;

function recordOrigin(target: EventTarget | null, viaKeyboard: boolean): void {
  if (!(target instanceof Element)) return;
  if (target === document.body || target === document.documentElement) return;
  const el = target.closest<HTMLElement>(INTERACTIVE_SELECTOR) ?? (target instanceof HTMLElement ? target : null);
  if (!el || el === document.body || el === document.documentElement) return;
  const rect = el.getBoundingClientRect();
  if (rect.width <= 0 && rect.height <= 0) return;
  lastOrigin = {
    element: el,
    rect: snapshotRect(rect),
    timestamp: performance.now(),
    viaKeyboard,
  };
}

export function ensureInteractionTracker(): void {
  if (trackerInstalled || typeof window === 'undefined' || typeof document === 'undefined') return;
  trackerInstalled = true;
  // 挂到 window 捕获阶段并在 main.tsx 顶层初始化，确保早于弹窗/下拉组件的捕获监听器执行。
  window.addEventListener(
    'pointerdown',
    (e) => {
      lastInputModality = 'pointer';
      recordOrigin(e.target, false);
    },
    { capture: true, passive: true },
  );
  window.addEventListener(
    'keydown',
    (e) => {
      if (!['Shift', 'Control', 'Alt', 'Meta'].includes(e.key)) {
        lastInputModality = 'keyboard';
        lastKeyboardAt = performance.now();
      }
      if (
        e.key === 'Enter' ||
        e.key === ' ' ||
        e.key === 'Escape' ||
        e.key === 'Delete' ||
        e.key === 'Backspace' ||
        e.key.startsWith('Arrow')
      ) {
        const active = document.activeElement;
        const originTarget =
          active && active !== document.body && active !== document.documentElement ? active : e.target;
        recordOrigin(originTarget, true);
      }
    },
    { capture: true, passive: true },
  );
}

/** 最近一次交互是否为键盘导航（避免鼠标操作后出现突兀焦点框，同时保留键盘可达性）。 */
export function isKeyboardModality(): boolean {
  ensureInteractionTracker();
  return lastInputModality === 'keyboard';
}

/** 获取最近 `maxAgeMs` 毫秒内交互触发的控件位置与输入方式。 */
export function getRecentTriggerOrigin(maxAgeMs = 700): TriggerOrigin | null {
  ensureInteractionTracker();
  if (lastOrigin && performance.now() - lastOrigin.timestamp <= maxAgeMs) {
    if (lastOrigin.element?.isConnected) {
      const liveRect = lastOrigin.element.getBoundingClientRect();
      if (liveRect.width > 0 || liveRect.height > 0) {
        return { ...lastOrigin, rect: snapshotRect(liveRect) };
      }
    }
    return lastOrigin;
  }
  const active = typeof document !== 'undefined' ? document.activeElement : null;
  if (active instanceof HTMLElement && active !== document.body) {
    const rect = active.getBoundingClientRect();
    if (rect.width > 0 && rect.height > 0) {
      return { element: active, rect: snapshotRect(rect), timestamp: performance.now(), viaKeyboard: true };
    }
  }
  return null;
}

export function wasRecentKeyboardInput(maxAgeMs = 500): boolean {
  ensureInteractionTracker();
  return lastKeyboardAt > 0 && performance.now() - lastKeyboardAt <= maxAgeMs;
}

/** 延迟卸载状态机（移植自 Collate）：关闭时保持挂载播放退场动画，结束后调用 `finishExit` 真正卸载。 */
export function usePresence(
  open: boolean,
  fallbackExitMs = 260,
): {
  mounted: boolean;
  closing: boolean;
  finishExit: () => void;
} {
  const [mounted, setMounted] = useState(open);
  const timerRef = useRef<number | null>(null);

  if (open && !mounted) {
    setMounted(true);
  }

  const clearTimer = useCallback(() => {
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
      timerRef.current = null;
    }
  }, []);

  const finishExit = useCallback(() => {
    clearTimer();
    setMounted(false);
  }, [clearTimer]);

  useEffect(() => {
    if (open) {
      clearTimer();
      return;
    }
    if (!mounted) return;
    clearTimer();
    timerRef.current = window.setTimeout(() => {
      timerRef.current = null;
      setMounted(false);
    }, fallbackExitMs);
    return clearTimer;
  }, [open, mounted, fallbackExitMs, clearTimer]);

  return { mounted: open || mounted, closing: !open && mounted, finishExit };
}

/** 为下拉菜单 / 浮层播放统一的角点展开、选项错峰与 `fill: 'forwards'` 退场动画。 */
export function animatePopoverEnter(
  menu: HTMLElement | null,
  options: {
    viaKeyboard?: boolean;
    originX?: number;
    originY?: number;
    itemSelector?: string;
    duration?: number;
  } = {},
): Animation[] {
  if (!menu) return [];
  const { viaKeyboard = false, originX = 0, originY = -6, itemSelector, duration = 220 } = options;
  const anims: Animation[] = [];
  if (prefersReducedMotion()) {
    const a = safeAnimate(menu, [{ opacity: 0 }, { opacity: 1 }], {
      duration: REDUCED_FADE_MS,
      easing: 'ease',
    });
    if (a) anims.push(a);
    return anims;
  }
  const total = motionDuration(duration, viaKeyboard);
  const a = safeAnimate(
    menu,
    [
      { opacity: 0, transform: `translate3d(${originX}px, ${originY}px, 0) scale(0.92)` },
      { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1)' },
    ],
    { duration: total, easing: MOTION_EASE },
  );
  if (a) anims.push(a);

  if (itemSelector) {
    const items = menu.querySelectorAll<HTMLElement>(itemSelector);
    const maxStagger = Math.min(items.length, 6);
    for (let i = 0; i < maxStagger; i++) {
      const ia = safeAnimate(
        items[i],
        [
          { opacity: 0, transform: 'translate3d(0, -4px, 0)' },
          { opacity: 1, transform: 'translate3d(0, 0, 0)' },
        ],
        {
          duration: motionDuration(155, viaKeyboard),
          delay: Math.round((50 + i * 24) * (viaKeyboard ? 0.75 : 1)),
          easing: MOTION_EASE,
          fill: 'backwards',
        },
      );
      if (ia) anims.push(ia);
    }
  }
  return anims;
}

export function animatePopoverExit(
  menu: HTMLElement | null,
  options: {
    viaKeyboard?: boolean;
    originX?: number;
    originY?: number;
    duration?: number;
  } = {},
): Animation[] {
  if (!menu) return [];
  const { viaKeyboard = false, originX = 0, originY = -5, duration = 175 } = options;
  if (prefersReducedMotion()) {
    const a = safeAnimate(menu, [{ opacity: 1 }, { opacity: 0 }], {
      duration: REDUCED_FADE_MS,
      easing: 'ease',
      fill: 'forwards',
    });
    return a ? [a] : [];
  }
  const a = safeAnimate(
    menu,
    [
      { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1)' },
      { opacity: 0, transform: `translate3d(${originX}px, ${originY}px, 0) scale(0.92)` },
    ],
    { duration: motionDuration(duration, viaKeyboard), easing: MOTION_EASE, fill: 'forwards' },
  );
  return a ? [a] : [];
}

/**
 * 视口碰撞感知浮层定位（移植自 Collate）：
 * 保证下拉菜单永远不超出窗口左右/上下边界，且在底部空间不足时自动上翻并约束最大高度。
 */
export function computeFloatingMenuLayout(
  trigger: Pick<RectSnapshot, 'left' | 'right' | 'top' | 'bottom' | 'width'>,
  viewport: { width: number; height: number },
  measured: { width: number; height: number },
  options: {
    align?: 'left' | 'right';
    matchTriggerWidth?: boolean;
    minWidth?: number;
    maxWidth?: number;
    maxHeight?: number;
    gap?: number;
    margin?: number;
  } = {},
): FloatingMenuLayout {
  const {
    align = 'left',
    matchTriggerWidth = false,
    minWidth: optMinW = 0,
    maxWidth: optMaxW = 360,
    maxHeight: optMaxH = 280,
    gap = 4,
    margin = 8,
  } = options;

  const vw = Math.max(120, viewport.width);
  const vh = Math.max(120, viewport.height);
  const viewportMaxW = Math.max(80, vw - margin * 2);
  const maxWidth = matchTriggerWidth
    ? Math.min(Math.max(80, trigger.width), viewportMaxW)
    : Math.min(optMaxW, viewportMaxW);
  const minWidth = matchTriggerWidth ? maxWidth : Math.min(Math.max(trigger.width, optMinW), maxWidth);
  const effectiveWidth = matchTriggerWidth
    ? maxWidth
    : Math.max(minWidth, Math.min(measured.width || minWidth, maxWidth));

  const alignRight = align === 'right';
  const preferredLeft = alignRight ? trigger.right - effectiveWidth : trigger.left;
  const left = Math.max(margin, Math.min(preferredLeft, vw - effectiveWidth - margin));

  const spaceBelow = Math.max(0, vh - trigger.bottom - gap - margin);
  const spaceAbove = Math.max(0, trigger.top - gap - margin);
  const desiredHeight = Math.min(optMaxH, measured.height > 0 ? measured.height : optMaxH);
  const flipTop = desiredHeight > spaceBelow && spaceAbove > spaceBelow;
  const placement: 'bottom' | 'top' = flipTop ? 'top' : 'bottom';
  const availableSpace = flipTop ? spaceAbove : spaceBelow;
  const maxHeight = Math.max(96, Math.min(optMaxH, availableSpace));

  const originX = alignRight || left + effectiveWidth / 2 < trigger.left + trigger.width / 2 ? 'right' : 'left';
  const transformOrigin = `${placement === 'top' ? 'bottom' : 'top'} ${originX}`;

  return {
    left: Math.round(left),
    ...(placement === 'top'
      ? { bottom: Math.round(Math.max(margin, vh - trigger.top + gap)) }
      : { top: Math.round(Math.max(margin, trigger.bottom + gap)) }),
    ...(matchTriggerWidth ? { width: Math.round(maxWidth) } : {}),
    minWidth: Math.round(minWidth),
    maxWidth: Math.round(maxWidth),
    maxHeight: Math.round(maxHeight),
    placement,
    alignRight: originX === 'right',
    transformOrigin,
  };
}

/** 仅在容器自身内部垂直滚动定位子项，绝不调用 `scrollIntoView()` 以防把外层容器挤走。 */
export function scrollChildIntoView(container: HTMLElement | null, child: HTMLElement | null): void {
  if (!container || !child) return;
  const top = child.offsetTop;
  const bottom = top + child.offsetHeight;
  if (top < container.scrollTop) {
    container.scrollTop = top;
  } else if (bottom > container.scrollTop + container.clientHeight) {
    container.scrollTop = bottom - container.clientHeight;
  }
}

/* Portal 逻辑归属映射，用于嵌套浮层外部点击判定。 */
const portalOwnerMap = new WeakMap<HTMLElement, HTMLElement>();

export function registerPortalOwner(portalEl: HTMLElement | null, ownerEl: HTMLElement | null): void {
  if (!portalEl) return;
  if (ownerEl) portalOwnerMap.set(portalEl, ownerEl);
  else portalOwnerMap.delete(portalEl);
}

export function containsWithPortals(container: HTMLElement | null, target: Node | null): boolean {
  if (!container || !target) return false;
  if (container.contains(target)) return true;
  let el: HTMLElement | null = target instanceof HTMLElement ? target : target.parentElement;
  while (el) {
    const owner = portalOwnerMap.get(el);
    if (owner) {
      if (container.contains(owner)) return true;
      el = owner;
      continue;
    }
    el = el.parentElement;
  }
  return false;
}
