/**
 * 悬浮滚动条（Overlay Scrollbar）纯几何计算模块。
 * 参考 VS Code `ScrollbarState` 的最小滑块保护与线性映射算法，
 * 脱离 DOM 独立单测，供 `<ScrollArea>` 在每帧同步滑块尺寸与位移。
 */

/** 判定容器发生溢出的最小像素差（过滤高分屏亚像素取整导致的 0.5~1px 误报）。 */
export const OVERFLOW_EPSILON = 1;

/** 滑块在常规高度轨道下的最小可抓取长度（px）。 */
export const MIN_THUMB_SIZE = 36;

/** 长列表舒适模式下（如上千条会话选择器）的最小滑块高度（px）。 */
export const COMFORTABLE_MIN_THUMB_SIZE = 44;

/** 轨道距容器边缘的内缩距离（px），需与 `.xscroll-track` CSS 保持一致。 */
export const TRACK_INSET = 3;

/** 纵横双滚动条同时出现时为右下角预留的避让间距（px），需与 CSS 保持一致。 */
export const TRACK_CORNER_GAP = 10;

export interface ScrollbarMetricsInput {
  viewportSize: number;
  scrollSize: number;
  scrollOffset: number;
  trackSize: number;
  minThumbSize?: number;
}

export interface ScrollbarMetrics {
  needed: boolean;
  thumbSize: number;
  thumbOffset: number;
  maxScroll: number;
  maxThumbOffset: number;
}

export interface ScrollShadows {
  top: boolean;
  bottom: boolean;
}

function clamp(value: number, min: number, max: number): number {
  if (value < min) return min;
  if (value > max) return max;
  return value;
}

/**
 * 根据视口尺寸、内容总长、当前滚动偏移与轨道长度计算滑块几何参数。
 */
export function computeScrollbarMetrics({
  viewportSize,
  scrollSize,
  scrollOffset,
  trackSize,
  minThumbSize = MIN_THUMB_SIZE,
}: ScrollbarMetricsInput): ScrollbarMetrics {
  const maxScroll = scrollSize - viewportSize;
  if (viewportSize <= 0 || trackSize <= 0 || maxScroll <= OVERFLOW_EPSILON) {
    return {
      needed: false,
      thumbSize: 0,
      thumbOffset: 0,
      maxScroll: 0,
      maxThumbOffset: 0,
    };
  }

  // 在很矮的滚动容器（如 max-height: 92px）内，按比例限制最小滑块并始终不超过 trackSize，避免 clamp 反转
  const effectiveMin = Math.min(trackSize, minThumbSize, Math.max(12, Math.floor(trackSize * 0.45)));
  const proportional = Math.round((viewportSize / scrollSize) * trackSize);
  const thumbSize = clamp(proportional, effectiveMin, trackSize);
  const maxThumbOffset = Math.max(0, trackSize - thumbSize);
  const clampedScroll = clamp(scrollOffset, 0, maxScroll);
  const thumbOffset = maxScroll > 0 ? (clampedScroll / maxScroll) * maxThumbOffset : 0;

  return {
    needed: true,
    thumbSize,
    thumbOffset,
    maxScroll,
    maxThumbOffset,
  };
}

/**
 * 计算单轴有效轨道长度（已扣除上下/左右内缩以及双轴共存时的角落避让）。
 */
export function computeTrackSize(viewportSize: number, hasOppositeScrollbar: boolean): number {
  const gap = hasOppositeScrollbar ? TRACK_CORNER_GAP : 0;
  return Math.max(0, viewportSize - TRACK_INSET * 2 - gap);
}

/**
 * 根据拖动起点的滚动偏移与指针位移（px）反推目标 `scrollTop` / `scrollLeft`。
 */
export function computeScrollFromDelta(startScroll: number, deltaPx: number, metrics: ScrollbarMetrics): number {
  if (!metrics.needed || metrics.maxThumbOffset <= 0 || metrics.maxScroll <= 0) {
    return 0;
  }
  const scrollDelta = (deltaPx / metrics.maxThumbOffset) * metrics.maxScroll;
  return clamp(startScroll + scrollDelta, 0, metrics.maxScroll);
}

/**
 * 根据点击轨道相对起点的像素偏移反推目标 `scrollTop` / `scrollLeft`（使滑块中心对齐点击处）。
 */
export function computeScrollFromTrackClick(clickOffsetPx: number, metrics: ScrollbarMetrics): number {
  if (!metrics.needed || metrics.maxThumbOffset <= 0 || metrics.maxScroll <= 0) {
    return 0;
  }
  const targetThumbOffset = clamp(clickOffsetPx - metrics.thumbSize / 2, 0, metrics.maxThumbOffset);
  return clamp((targetThumbOffset / metrics.maxThumbOffset) * metrics.maxScroll, 0, metrics.maxScroll);
}

/**
 * 判断顶部/底部是否已有滚出内容，用于渲染 VS Code 风格的 3px 滚出内阴影。
 */
export function computeScrollShadows(scrollTop: number, scrollHeight: number, clientHeight: number): ScrollShadows {
  const maxScroll = Math.max(0, scrollHeight - clientHeight);
  if (maxScroll <= OVERFLOW_EPSILON) {
    return { top: false, bottom: false };
  }
  return {
    top: scrollTop > OVERFLOW_EPSILON,
    bottom: maxScroll - scrollTop > OVERFLOW_EPSILON,
  };
}
