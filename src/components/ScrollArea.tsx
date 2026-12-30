import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  type CSSProperties,
  type HTMLAttributes,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  type Ref,
  type UIEvent as ReactUIEvent,
} from 'react';
import {
  COMFORTABLE_MIN_THUMB_SIZE,
  MIN_THUMB_SIZE,
  OVERFLOW_EPSILON,
  computeScrollFromDelta,
  computeScrollFromTrackClick,
  computeScrollbarMetrics,
  computeScrollShadows,
  computeTrackSize,
  type ScrollbarMetrics,
} from '../scrollbar';

export type ScrollAreaAxis = 'y' | 'x' | 'both' | 'none';
export type ScrollAreaLayout = 'auto' | 'fill' | 'grow';
export type ScrollAreaVisibility = 'always' | 'subtle';
export type ScrollAreaSize = 'default' | 'comfortable';
export type ScrollAreaViewportTag = 'div' | 'ul' | 'pre' | 'section';

export interface ScrollAreaProps {
  children?: ReactNode;
  /** 外层 `.xscroll` 包装器的额外类名（仅用于定位/局部覆写，原有滚动容器类请放到 `viewportClassName`）。 */
  className?: string;
  /** 外层 `.xscroll` 包装器的内联样式。 */
  style?: CSSProperties;
  /** 内部真正负责原生滚动的视口元素标签（保留 `<ul>`/`<pre>`/`<section>` 语义）。 */
  viewportAs?: ScrollAreaViewportTag;
  /** 内部滚动视口的类名：原容器 class（如 `.settings-body`、`.panel-scroll`）应直接挂这里以保持子选择器与 `closest()` 语义。 */
  viewportClassName?: string;
  /** 内部滚动视口的内联样式。 */
  viewportStyle?: CSSProperties;
  /** 指向内部真正滚动视口元素的 ref（支持 RefObject 或 callback ref）。 */
  viewportRef?: Ref<HTMLElement>;
  /** 透传到内部滚动视口的原生 HTML 属性（如 `role`、`tabIndex`、`aria-*`、`onKeyDown`、`onFocus`、`onMouseLeave`）。 */
  viewportProps?: Omit<HTMLAttributes<HTMLElement>, 'className' | 'style' | 'children' | 'onScroll'>;
  /** 监听视口原生滚动事件。 */
  onScroll?: (event: ReactUIEvent<HTMLElement>) => void;
  /** 启用的滚动条方向，默认 `'y'`。 */
  axis?: ScrollAreaAxis;
  /**
   * 容器在父级 flex 列中的伸缩模式：
   * - `'auto'`（默认）：不主动拉伸，跟随内容或自身 `max-height`（如 `.remote-models-list`、`.scope-chips`）；
   * - `'fill'`：`flex: 1 1 0%; min-height: 0`（用于定高 flex 面板，如 `.panel-scroll`、`.settings-body`、`.report-scroll`）；
   * - `'grow'`：`flex: 1 1 auto; min-height: 0`（用于带 `max-height` 的弹性浮层，如 `.cd-body`、`.ws-list`、`.mp-list`）。
   */
  layout?: ScrollAreaLayout;
  /**
   * 静止态显隐策略（均为悬浮不占位，零布局抖动）：
   * - `'always'`（默认）：常驻 + 交互提亮，适合设置页、报告区、弹窗与下拉列表，避免假底效应；
   * - `'subtle'`：更轻的静止透明度 + hover/滚动提亮，适合多栏并排的侧边栏与分栏列表。
   */
  visibility?: ScrollAreaVisibility;
  /**
   * 滚动条尺寸与抓取热区：
   * - `'default'`（默认）：10px 热区、最小 36px 滑块；
   * - `'comfortable'`：14px 宽热区、最小 44px 滑块，适合上千条会话等超长列表。
   */
  size?: ScrollAreaSize;
  /** 当 `scrollTop > 0` 时在顶边叠加一条克制的 3px 内阴影，提示上方有已卷出内容。 */
  topShadow?: boolean;
}

const SCROLLING_IDLE_MS = 600;
const MAX_OBSERVED_DIRECT_CHILDREN = 64;

function assignRef<T>(ref: Ref<T> | undefined, value: T | null): void {
  if (!ref) return;
  if (typeof ref === 'function') {
    ref(value);
  } else {
    (ref as { current: T | null }).current = value;
  }
}

/**
 * 悬浮滚动条容器（Overlay Scrollbar）：
 * - 保留浏览器原生滚动物理（触控板惯性、橡皮筋回弹、键盘滚动、无障碍、`scrollIntoView`）；
 * - 隐藏原生占位滚动条，在外层叠放 `position: absolute` 的悬浮滑块，彻底消除内容增高时的横向挤压抖动；
 * - 全程在 rAF 内直接更新 DOM 滑块 transform，滚动与流式输出期间零 React 重渲染。
 */
export function ScrollArea({
  children,
  className = '',
  style,
  viewportAs = 'div',
  viewportClassName = '',
  viewportStyle,
  viewportRef,
  viewportProps,
  onScroll,
  axis = 'y',
  layout = 'auto',
  visibility = 'always',
  size = 'default',
  topShadow = false,
}: ScrollAreaProps) {
  const rootRef = useRef<HTMLDivElement>(null);
  const innerViewportRef = useRef<HTMLElement | null>(null);
  const vThumbRef = useRef<HTMLDivElement>(null);
  const hThumbRef = useRef<HTMLDivElement>(null);

  const metricsYRef = useRef<ScrollbarMetrics>({
    needed: false,
    thumbSize: 0,
    thumbOffset: 0,
    maxScroll: 0,
    maxThumbOffset: 0,
  });
  const metricsXRef = useRef<ScrollbarMetrics>({
    needed: false,
    thumbSize: 0,
    thumbOffset: 0,
    maxScroll: 0,
    maxThumbOffset: 0,
  });

  const rafRef = useRef<number>(0);
  const scrollTimerRef = useRef<number>(0);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  const lastStateRef = useRef({
    hasY: false,
    hasX: false,
    vSize: -1,
    vOffset: -1,
    hSize: -1,
    hOffset: -1,
    shadowTop: false,
  });

  const enableY = axis === 'y' || axis === 'both';
  const enableX = axis === 'x' || axis === 'both';

  const setViewportNode = useCallback(
    (node: HTMLElement | null) => {
      innerViewportRef.current = node;
      assignRef(viewportRef, node);
    },
    [viewportRef],
  );

  const syncNow = useCallback(() => {
    const root = rootRef.current;
    const viewport = innerViewportRef.current;
    if (!root || !viewport) return;

    const clientHeight = viewport.clientHeight;
    const scrollHeight = viewport.scrollHeight;
    const scrollTop = viewport.scrollTop;
    const clientWidth = viewport.clientWidth;
    const scrollWidth = viewport.scrollWidth;
    const scrollLeft = viewport.scrollLeft;

    const rawHasX = enableX && scrollWidth - clientWidth > OVERFLOW_EPSILON;
    const minThumbSize = size === 'comfortable' ? COMFORTABLE_MIN_THUMB_SIZE : MIN_THUMB_SIZE;

    const vMetrics = enableY
      ? computeScrollbarMetrics({
          viewportSize: clientHeight,
          scrollSize: scrollHeight,
          scrollOffset: scrollTop,
          trackSize: computeTrackSize(clientHeight, rawHasX),
          minThumbSize,
        })
      : { needed: false, thumbSize: 0, thumbOffset: 0, maxScroll: 0, maxThumbOffset: 0 };

    const hMetrics = enableX
      ? computeScrollbarMetrics({
          viewportSize: clientWidth,
          scrollSize: scrollWidth,
          scrollOffset: scrollLeft,
          trackSize: computeTrackSize(clientWidth, vMetrics.needed),
          minThumbSize,
        })
      : { needed: false, thumbSize: 0, thumbOffset: 0, maxScroll: 0, maxThumbOffset: 0 };

    metricsYRef.current = vMetrics;
    metricsXRef.current = hMetrics;

    const last = lastStateRef.current;

    if (last.hasY !== vMetrics.needed) {
      last.hasY = vMetrics.needed;
      if (vMetrics.needed) root.dataset.hasY = 'true';
      else delete root.dataset.hasY;
    }

    if (last.hasX !== hMetrics.needed) {
      last.hasX = hMetrics.needed;
      if (hMetrics.needed) root.dataset.hasX = 'true';
      else delete root.dataset.hasX;
    }

    const vThumb = vThumbRef.current;
    if (vThumb && vMetrics.needed) {
      const nextSize = Math.round(vMetrics.thumbSize);
      const nextOffset = Math.round(vMetrics.thumbOffset * 2) / 2;
      if (last.vSize !== nextSize) {
        last.vSize = nextSize;
        vThumb.style.height = `${nextSize}px`;
      }
      if (last.vOffset !== nextOffset) {
        last.vOffset = nextOffset;
        vThumb.style.transform = `translate3d(0, ${nextOffset}px, 0)`;
      }
    } else {
      last.vSize = -1;
      last.vOffset = -1;
    }

    const hThumb = hThumbRef.current;
    if (hThumb && hMetrics.needed) {
      const nextSize = Math.round(hMetrics.thumbSize);
      const nextOffset = Math.round(hMetrics.thumbOffset * 2) / 2;
      if (last.hSize !== nextSize) {
        last.hSize = nextSize;
        hThumb.style.width = `${nextSize}px`;
      }
      if (last.hOffset !== nextOffset) {
        last.hOffset = nextOffset;
        hThumb.style.transform = `translate3d(${nextOffset}px, 0, 0)`;
      }
    } else {
      last.hSize = -1;
      last.hOffset = -1;
    }

    if (topShadow) {
      const nextShadowTop = computeScrollShadows(scrollTop, scrollHeight, clientHeight).top;
      if (last.shadowTop !== nextShadowTop) {
        last.shadowTop = nextShadowTop;
        if (nextShadowTop) root.dataset.scrolledTop = 'true';
        else delete root.dataset.scrolledTop;
      }
    } else if (last.shadowTop) {
      last.shadowTop = false;
      delete root.dataset.scrolledTop;
    }
  }, [enableX, enableY, size, topShadow]);

  const scheduleSync = useCallback(() => {
    if (rafRef.current !== 0) return;
    rafRef.current = window.requestAnimationFrame(() => {
      rafRef.current = 0;
      syncNow();
    });
  }, [syncNow]);

  const markScrolling = useCallback(() => {
    const root = rootRef.current;
    if (!root) return;
    if (root.dataset.scrolling !== 'true') {
      root.dataset.scrolling = 'true';
    }
    if (scrollTimerRef.current) {
      window.clearTimeout(scrollTimerRef.current);
    }
    scrollTimerRef.current = window.setTimeout(() => {
      scrollTimerRef.current = 0;
      if (rootRef.current) {
        delete rootRef.current.dataset.scrolling;
      }
    }, SCROLLING_IDLE_MS);
  }, []);

  useLayoutEffect(() => {
    syncNow();
  }, [syncNow]);

  useEffect(() => {
    const viewport = innerViewportRef.current;
    if (!viewport) return;

    if (!enableY && !enableX && !topShadow) {
      if (rafRef.current !== 0) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = 0;
      }
      if (scrollTimerRef.current !== 0) {
        window.clearTimeout(scrollTimerRef.current);
        scrollTimerRef.current = 0;
      }
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
      if (rootRef.current) {
        delete rootRef.current.dataset.scrolling;
      }
      syncNow();
      return;
    }

    const observedChildren = new Set<Element>();
    const resizeObserver =
      typeof ResizeObserver === 'function'
        ? new ResizeObserver(() => {
            scheduleSync();
          })
        : null;

    const syncObservedChildren = () => {
      if (!resizeObserver) return;
      const nextChildren = new Set<Element>();
      const childrenList = viewport.children;
      // 最多订阅前 MAX_OBSERVED_DIRECT_CHILDREN 个直接子元素（超出时保留前 64 个而非完全放弃），
      // 并配合下方 MutationObserver 与图片 load 捕获事件覆盖大列表尺寸变化。
      const limit = Math.min(childrenList.length, MAX_OBSERVED_DIRECT_CHILDREN);
      for (let i = 0; i < limit; i++) {
        nextChildren.add(childrenList[i]);
      }
      for (const prev of observedChildren) {
        if (!nextChildren.has(prev)) {
          resizeObserver.unobserve(prev);
          observedChildren.delete(prev);
        }
      }
      for (const next of nextChildren) {
        if (!observedChildren.has(next)) {
          resizeObserver.observe(next);
          observedChildren.add(next);
        }
      }
    };

    if (resizeObserver) {
      resizeObserver.observe(viewport);
      syncObservedChildren();
    }

    const onMediaLoad = () => scheduleSync();
    viewport.addEventListener('load', onMediaLoad, true);

    const mutationObserver =
      typeof MutationObserver === 'function'
        ? new MutationObserver((records) => {
            let directChanged = false;
            for (const record of records) {
              if (record.type === 'childList' && record.target === viewport) {
                directChanged = true;
                break;
              }
            }
            if (directChanged) syncObservedChildren();
            scheduleSync();
          })
        : null;

    mutationObserver?.observe(viewport, {
      childList: true,
      subtree: true,
      characterData: true,
    });

    syncNow();

    return () => {
      viewport.removeEventListener('load', onMediaLoad, true);
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
      if (rafRef.current !== 0) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = 0;
      }
      if (scrollTimerRef.current !== 0) {
        window.clearTimeout(scrollTimerRef.current);
        scrollTimerRef.current = 0;
      }
      if (rootRef.current) {
        delete rootRef.current.dataset.scrolling;
      }
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    };
  }, [enableX, enableY, scheduleSync, syncNow, topShadow, viewportAs]);

  const handleViewportScroll = useCallback(
    (event: ReactUIEvent<HTMLElement>) => {
      if (event.target !== event.currentTarget) return;
      markScrolling();
      scheduleSync();
      onScroll?.(event);
    },
    [markScrolling, onScroll, scheduleSync],
  );

  const startThumbDrag = useCallback(
    (direction: 'y' | 'x', event: ReactPointerEvent<HTMLDivElement>) => {
      if (event.button !== 0) return;
      const viewport = innerViewportRef.current;
      const root = rootRef.current;
      if (!viewport || !root) return;

      event.preventDefault();
      event.stopPropagation();

      syncNow();
      const startMetrics = direction === 'y' ? { ...metricsYRef.current } : { ...metricsXRef.current };
      if (!startMetrics.needed || startMetrics.maxThumbOffset <= 0) return;

      const startPointer = direction === 'y' ? event.clientY : event.clientX;
      const startScroll = direction === 'y' ? viewport.scrollTop : viewport.scrollLeft;
      const thumbEl = event.currentTarget;
      const pointerId = event.pointerId;

      root.dataset.dragging = direction;
      try {
        thumbEl.setPointerCapture(pointerId);
      } catch {
        /* 忽略不支持 PointerCapture 的合成事件环境 */
      }

      const onPointerMove = (moveEvent: PointerEvent) => {
        if (moveEvent.pointerId !== pointerId) return;
        const currentPointer = direction === 'y' ? moveEvent.clientY : moveEvent.clientX;
        const nextScroll = computeScrollFromDelta(startScroll, currentPointer - startPointer, startMetrics);
        if (direction === 'y') {
          viewport.scrollTop = nextScroll;
        } else {
          viewport.scrollLeft = nextScroll;
        }
        markScrolling();
        scheduleSync();
      };

      const onPointerEnd = (endEvent: PointerEvent) => {
        if (endEvent.pointerId !== pointerId) return;
        finish();
      };

      const finish = () => {
        if (dragCleanupRef.current === finish) {
          dragCleanupRef.current = null;
        }
        delete root.dataset.dragging;
        window.removeEventListener('pointermove', onPointerMove);
        window.removeEventListener('pointerup', onPointerEnd);
        window.removeEventListener('pointercancel', onPointerEnd);
        thumbEl.removeEventListener('lostpointercapture', onPointerEnd);
        try {
          if (thumbEl.hasPointerCapture(pointerId)) {
            thumbEl.releasePointerCapture(pointerId);
          }
        } catch {
          /* 忽略 */
        }
      };

      dragCleanupRef.current?.();
      dragCleanupRef.current = finish;
      window.addEventListener('pointermove', onPointerMove);
      window.addEventListener('pointerup', onPointerEnd);
      window.addEventListener('pointercancel', onPointerEnd);
      thumbEl.addEventListener('lostpointercapture', onPointerEnd);
    },
    [markScrolling, scheduleSync, syncNow],
  );

  const handleTrackPointerDown = useCallback(
    (direction: 'y' | 'x', event: ReactPointerEvent<HTMLDivElement>) => {
      if (event.button !== 0 || event.target !== event.currentTarget) return;
      const viewport = innerViewportRef.current;
      if (!viewport) return;

      event.preventDefault();
      event.stopPropagation();

      syncNow();
      const metrics = direction === 'y' ? metricsYRef.current : metricsXRef.current;
      if (!metrics.needed || metrics.maxThumbOffset <= 0) return;

      const rect = event.currentTarget.getBoundingClientRect();
      const clickOffset = direction === 'y' ? event.clientY - rect.top : event.clientX - rect.left;
      const nextScroll = computeScrollFromTrackClick(clickOffset, metrics);
      if (direction === 'y') {
        viewport.scrollTop = nextScroll;
      } else {
        viewport.scrollLeft = nextScroll;
      }
      markScrolling();
      scheduleSync();
    },
    [markScrolling, scheduleSync, syncNow],
  );

  const rootClasses = [
    'xscroll',
    layout === 'fill' ? 'is-fill' : layout === 'grow' ? 'is-grow' : '',
    visibility === 'subtle' ? 'is-subtle' : '',
    size === 'comfortable' ? 'is-comfortable' : '',
    className,
  ]
    .filter(Boolean)
    .join(' ');

  const mergedViewportClassName = ['xscroll-viewport', viewportClassName].filter(Boolean).join(' ');

  const ViewportTag = viewportAs;

  return (
    <div ref={rootRef} className={rootClasses} style={style} onPointerEnter={scheduleSync}>
      <ViewportTag
        {...(viewportProps as Record<string, unknown>)}
        ref={setViewportNode as Ref<never>}
        className={mergedViewportClassName}
        style={viewportStyle}
        onScroll={handleViewportScroll}
      >
        {children}
      </ViewportTag>

      {topShadow && <div className="xscroll-shadow-top" aria-hidden="true" />}

      {enableY && (
        <div
          className="xscroll-track vertical"
          aria-hidden="true"
          onPointerDown={(event) => handleTrackPointerDown('y', event)}
          onClick={(event) => event.stopPropagation()}
        >
          <div
            ref={vThumbRef}
            className="xscroll-thumb"
            onPointerDown={(event) => startThumbDrag('y', event)}
            onClick={(event) => event.stopPropagation()}
          />
        </div>
      )}

      {enableX && (
        <div
          className="xscroll-track horizontal"
          aria-hidden="true"
          onPointerDown={(event) => handleTrackPointerDown('x', event)}
          onClick={(event) => event.stopPropagation()}
        >
          <div
            ref={hThumbRef}
            className="xscroll-thumb"
            onPointerDown={(event) => startThumbDrag('x', event)}
            onClick={(event) => event.stopPropagation()}
          />
        </div>
      )}
    </div>
  );
}
