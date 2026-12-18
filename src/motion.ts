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
