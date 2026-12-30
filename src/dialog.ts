import { useCallback, useLayoutEffect, useRef, type RefObject } from 'react';
import {
  MOTION_EASE,
  REDUCED_FADE_MS,
  cancelAnimations,
  computeFlipOriginDelta,
  finishAnimations,
  getRecentTriggerOrigin,
  isKeyboardModality,
  motionDuration,
  prefersReducedMotion,
  safeAnimate,
  snapshotRect,
  wasRecentKeyboardInput,
  type RectSnapshot,
  type TriggerOrigin,
} from './motion';

export interface ModalDialogOptions {
  /** 打开后默认聚焦的元素选择器（仅键盘打开时生效）。 */
  initialFocusSelector?: string;
  /** 显式展开源矩形；不传则自动取最近触发控件。 */
  sourceRect?: RectSnapshot | null;
  /** 显式展开源元素引用：关闭时实时复测位置。 */
  sourceRef?: RefObject<HTMLElement | null>;
  /** 错峰淡入/先退的内部内容选择器（多个选择器用逗号分隔）。 */
  contentSelector?: string;
  /** 展开基准时长（ms）。 */
  enterDuration?: number;
  /** 退场基准时长（ms）。 */
  exitDuration?: number;
}

/**
 * 托管原生 `<dialog>` 的模态打开、触发源原位展开/收回、退场动画与焦点回归（移植自 Collate）：
 * - 打开时通过 `useLayoutEffect` 在首帧绘制前启动 FLIP，杜绝居中闪烁；
 * - 退场通过 `requestClose(onClosed, canClose)` 先播 `fill: 'forwards'` 退场再卸载，杜绝末帧闪回；
 * - 兼容 `prefers-reduced-motion: reduce`（仅保留 150ms 透明度渐变）。
 */
export function useModalDialog(
  ref: RefObject<HTMLDialogElement | null>,
  optionsOrFocus?: string | ModalDialogOptions,
): { requestClose: (onClosed: () => void, canClose?: () => boolean) => void } {
  const options: ModalDialogOptions =
    typeof optionsOrFocus === 'string' ? { initialFocusSelector: optionsOrFocus } : (optionsOrFocus ?? {});
  const {
    initialFocusSelector,
    sourceRect,
    sourceRef,
    contentSelector,
    enterDuration = 260,
    exitDuration = 210,
  } = options;

  const originRef = useRef<TriggerOrigin | null>(null);
  const animsRef = useRef<Animation[]>([]);
  const closingRef = useRef(false);
  const unmountedRef = useRef(false);
  const genRef = useRef(0);

  useLayoutEffect(() => {
    const dialog = ref.current;
    if (!dialog) return;
    unmountedRef.current = false;
    closingRef.current = false;
    const myGen = ++genRef.current;

    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const explicitEl = sourceRef?.current ?? null;
    const explicitRect =
      sourceRect ??
      (explicitEl
        ? (() => {
            const r = explicitEl.getBoundingClientRect();
            return r.width > 0 || r.height > 0 ? snapshotRect(r) : null;
          })()
        : null);
    const detectedOrigin = explicitRect
      ? {
          element: explicitEl,
          rect: explicitRect,
          timestamp: performance.now(),
          viaKeyboard: wasRecentKeyboardInput(),
        }
      : getRecentTriggerOrigin();
    originRef.current = detectedOrigin;

    dialog.classList.remove('is-closing');
    if (!dialog.open) dialog.showModal();

    const activeAnims: Animation[] = [];
    const reduced = prefersReducedMotion();
    const viaKeyboard = detectedOrigin?.viaKeyboard ?? false;
    const total = motionDuration(enterDuration, viaKeyboard);

    if (reduced) {
      const a = safeAnimate(dialog, [{ opacity: 0 }, { opacity: 1 }], {
        duration: REDUCED_FADE_MS,
        easing: 'ease',
      });
      if (a) activeAnims.push(a);
    } else {
      const dialogRect = dialog.getBoundingClientRect();
      if (detectedOrigin && (dialogRect.width > 0 || dialogRect.height > 0)) {
        const { dx, dy, sx, sy } = computeFlipOriginDelta(detectedOrigin.rect, dialogRect, 0.16);
        const shellAnim = safeAnimate(
          dialog,
          [
            {
              opacity: 0.35,
              transform: `translate3d(${dx}px, ${dy}px, 0) scale(${sx}, ${sy})`,
              borderRadius: '18px',
            },
            { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1, 1)', borderRadius: '14px' },
          ],
          { duration: total, easing: MOTION_EASE },
        );
        if (shellAnim) activeAnims.push(shellAnim);
      } else {
        const fallbackAnim = safeAnimate(
          dialog,
          [
            { opacity: 0, transform: 'scale(0.95)' },
            { opacity: 1, transform: 'scale(1)' },
          ],
          { duration: motionDuration(210, viaKeyboard), easing: MOTION_EASE },
        );
        if (fallbackAnim) activeAnims.push(fallbackAnim);
      }

      if (contentSelector) {
        const contentDelay = Math.round(total * 0.42);
        dialog.querySelectorAll<HTMLElement>(contentSelector).forEach((el) => {
          const ca = safeAnimate(el, [{ opacity: 0 }, { opacity: 1 }], {
            delay: contentDelay,
            duration: Math.max(80, total - contentDelay),
            easing: 'ease-out',
            fill: 'backwards',
          });
          if (ca) activeAnims.push(ca);
        });
      }
    }
    animsRef.current = activeAnims;

    // 防止原生 dialog.showModal() 默认把焦点落到 DOM 首个按钮（通常是右上角关闭 ×）：
    // - 键盘打开时聚焦有意义的初始安全控件（initialFocusSelector）；
    // - 鼠标点击打开时聚焦到 <dialog tabIndex={-1}> 容器本身，Esc/Tab 正常生效且不点亮突兀的关闭按钮焦点框。
    const openedByKeyboard = viaKeyboard || isKeyboardModality();
    const initialTarget =
      openedByKeyboard && initialFocusSelector ? dialog.querySelector<HTMLElement>(initialFocusSelector) : null;
    if (initialTarget) {
      initialTarget.focus({ preventScroll: true });
    } else {
      if (!dialog.hasAttribute('tabindex')) dialog.tabIndex = -1;
      dialog.focus({ preventScroll: true });
    }

    return () => {
      unmountedRef.current = true;
      if (genRef.current === myGen) genRef.current += 1;
      cancelAnimations(animsRef.current);
      animsRef.current = [];
      const focusWasInside = dialog.contains(document.activeElement) || document.activeElement === document.body;
      const shouldRestore =
        openedByKeyboard ||
        isKeyboardModality() ||
        previous instanceof HTMLInputElement ||
        previous instanceof HTMLTextAreaElement;
      if (dialog.open) dialog.close();
      if (focusWasInside && shouldRestore && previous?.isConnected) {
        window.requestAnimationFrame(() => {
          if (previous.isConnected) previous.focus({ preventScroll: true });
        });
      }
    };
    // 仅在弹窗挂载/卸载时执行一次（来源位置已在打开瞬间冻结）
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ref, initialFocusSelector]);

  const requestClose = useCallback(
    (onClosed: () => void, canClose?: () => boolean) => {
      if (closingRef.current) return;
      if (canClose && !canClose()) return;
      const dialog = ref.current;
      if (!dialog || !dialog.open) {
        onClosed();
        return;
      }

      closingRef.current = true;
      const myGen = ++genRef.current;
      cancelAnimations(animsRef.current);
      animsRef.current = [];

      const reduced = prefersReducedMotion();
      const viaKeyboard = wasRecentKeyboardInput();
      const total = motionDuration(exitDuration, viaKeyboard);
      const liveSourceEl = sourceRef?.current ?? originRef.current?.element ?? null;
      const liveTargetRect = liveSourceEl?.isConnected
        ? (() => {
            const r = liveSourceEl.getBoundingClientRect();
            return r.width > 0 || r.height > 0 ? snapshotRect(r) : (originRef.current?.rect ?? null);
          })()
        : (originRef.current?.rect ?? null);

      dialog.style.setProperty('--modal-exit-ms', `${reduced ? REDUCED_FADE_MS : total}ms`);
      dialog.classList.add('is-closing');

      const activeAnims: Animation[] = [];
      const waitAnims: Animation[] = [];

      if (reduced) {
        const a = safeAnimate(dialog, [{ opacity: 1 }, { opacity: 0 }], {
          duration: REDUCED_FADE_MS,
          easing: 'ease',
          fill: 'forwards',
        });
        if (a) {
          activeAnims.push(a);
          waitAnims.push(a);
        }
      } else {
        if (contentSelector) {
          const contentDur = Math.max(60, Math.round(total * 0.3));
          dialog.querySelectorAll<HTMLElement>(contentSelector).forEach((el) => {
            const ca = safeAnimate(el, [{ opacity: 1 }, { opacity: 0 }], {
              duration: contentDur,
              easing: 'ease-out',
              fill: 'forwards',
            });
            if (ca) activeAnims.push(ca);
          });
        }

        const dialogRect = dialog.getBoundingClientRect();
        if (liveTargetRect && (dialogRect.width > 0 || dialogRect.height > 0)) {
          const { dx, dy, sx, sy } = computeFlipOriginDelta(liveTargetRect, dialogRect, 0.16);
          const dlgA = safeAnimate(
            dialog,
            [
              { opacity: 1, transform: 'translate3d(0, 0, 0) scale(1, 1)' },
              { opacity: 0, transform: `translate3d(${dx}px, ${dy}px, 0) scale(${sx}, ${sy})` },
            ],
            { duration: total, easing: MOTION_EASE, fill: 'forwards' },
          );
          if (dlgA) {
            activeAnims.push(dlgA);
            waitAnims.push(dlgA);
          }
        } else {
          const fallbackA = safeAnimate(
            dialog,
            [
              { opacity: 1, transform: 'scale(1)' },
              { opacity: 0, transform: 'scale(0.95)' },
            ],
            { duration: Math.min(180, total), easing: MOTION_EASE, fill: 'forwards' },
          );
          if (fallbackA) {
            activeAnims.push(fallbackA);
            waitAnims.push(fallbackA);
          }
        }
      }

      animsRef.current = activeAnims;
      const done = () => {
        if (unmountedRef.current || genRef.current !== myGen) return;
        onClosed();
      };

      if (waitAnims.length === 0) {
        done();
        return;
      }
      void finishAnimations(waitAnims).then(done);
    },
    [ref, sourceRef, contentSelector, exitDuration],
  );

  return { requestClose };
}
