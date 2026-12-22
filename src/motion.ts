import { useCallback, useEffect, useRef, useState } from 'react';

export const MOTION_EASE = 'cubic-bezier(0.32, 0.72, 0, 1)';
export const REDUCED_FADE_MS = 150;

export function prefersReducedMotion(): boolean {
  if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return false;
  return window.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

export function safeAnimate(
  el: Element | null | undefined,
  keyframes: Keyframe[],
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

export function finishAnimations(anims: ReadonlyArray<Animation | null | undefined>): Promise<void> {
  const active = anims.filter((a): a is Animation => Boolean(a));
  if (active.length === 0) return Promise.resolve();
  return Promise.all(active.map((a) => a.finished)).then(
    () => undefined,
    () => undefined,
  );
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

export function animatePopoverEnter(
  menu: HTMLElement | null,
  options: { originX?: number; originY?: number; duration?: number } = {},
): Animation[] {
  if (!menu) return [];
  const { originX = 0, originY = -6, duration = 200 } = options;
  if (prefersReducedMotion()) {
    const a = safeAnimate(menu, [{ opacity: 0 }, { opacity: 1 }], {
      duration: REDUCED_FADE_MS,
      easing: 'ease',
    });
    return a ? [a] : [];
  }
  const a = safeAnimate(
    menu,
    [
      { opacity: 0, transform: `translate3d(${originX}px, ${originY}px, 0) scale(0.92)` },
      { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1)' },
    ],
    { duration, easing: MOTION_EASE },
  );
  return a ? [a] : [];
}

export function animatePopoverExit(
  menu: HTMLElement | null,
  options: { originX?: number; originY?: number; duration?: number } = {},
): Animation[] {
  if (!menu) return [];
  const { originX = 0, originY = -5, duration = 155 } = options;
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
    { duration, easing: MOTION_EASE, fill: 'forwards' },
  );
  return a ? [a] : [];
}
