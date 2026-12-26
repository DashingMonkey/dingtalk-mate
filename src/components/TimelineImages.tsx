import { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  ChevronLeft,
  ChevronRight,
  Image as ImageIcon,
  ImageOff,
  Maximize2,
  RotateCcw,
  X,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
import type { TodoImageData } from '../../shared/api';
import { rpc } from '../bridge';
import { formatDateTime } from '../lib';

const MAX_CACHE_ENTRIES = 60;
const MAX_CACHE_BYTES = 64 * 1024 * 1024;
const imageCache = new Map<string, TodoImageData>();
let imageCacheBytes = 0;
const inflightRequests = new Map<string, Promise<TodoImageData>>();

function cacheKey(todoId: string, path: string): string {
  return `${todoId}::${path}`;
}

function entryApproxBytes(data: TodoImageData): number {
  return Math.max(data.bytes, data.dataUrl.length);
}

function getCachedImage(todoId: string, path: string): TodoImageData | undefined {
  const key = cacheKey(todoId, path);
  const hit = imageCache.get(key);
  if (hit) {
    // 刷新 LRU 顺序
    imageCache.delete(key);
    imageCache.set(key, hit);
  }
  return hit;
}

function setCachedImage(todoId: string, path: string, data: TodoImageData) {
  const key = cacheKey(todoId, path);
  const prev = imageCache.get(key);
  if (prev) {
    imageCacheBytes = Math.max(0, imageCacheBytes - entryApproxBytes(prev));
    imageCache.delete(key);
  }
  imageCache.set(key, data);
  imageCacheBytes += entryApproxBytes(data);
  while (imageCache.size > MAX_CACHE_ENTRIES || (imageCache.size > 1 && imageCacheBytes > MAX_CACHE_BYTES)) {
    const oldestKey = imageCache.keys().next().value;
    if (oldestKey === undefined) break;
    const oldest = imageCache.get(oldestKey);
    if (oldest) {
      imageCacheBytes = Math.max(0, imageCacheBytes - entryApproxBytes(oldest));
    }
    imageCache.delete(oldestKey);
  }
}

export function evictTodoImages(todoIds: string[]) {
  if (todoIds.length === 0) return;
  const prefixes = todoIds.map((id) => `${id}::`);
  for (const [key, data] of imageCache.entries()) {
    if (prefixes.some((p) => key.startsWith(p))) {
      imageCacheBytes = Math.max(0, imageCacheBytes - entryApproxBytes(data));
      imageCache.delete(key);
    }
  }
}

export function loadTodoImage(todoId: string, path: string): Promise<TodoImageData> {
  const cached = getCachedImage(todoId, path);
  if (cached) return Promise.resolve(cached);

  const key = cacheKey(todoId, path);
  const existing = inflightRequests.get(key);
  if (existing) return existing;

  const promise = rpc<TodoImageData>('todo.readImage', { id: todoId, path })
    .then((data) => {
      setCachedImage(todoId, path, data);
      return data;
    })
    .finally(() => {
      inflightRequests.delete(key);
    });
  inflightRequests.set(key, promise);
  return promise;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(bytes >= 100 * 1024 ? 0 : 1)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

export interface TimelineImageItem {
  path: string;
  senderLabel: string;
  msgTime: number;
}

interface ThumbState {
  status: 'loading' | 'ready' | 'error';
  data?: TodoImageData;
  error?: string;
}

function TimelineThumb({
  todoId,
  path,
  single,
  onOpen,
  onLoaded,
}: {
  todoId: string;
  path: string;
  single: boolean;
  onOpen: (path: string) => void;
  onLoaded?: (path: string) => void;
}) {
  const [retryTick, setRetryTick] = useState(0);
  const onLoadedRef = useRef(onLoaded);
  onLoadedRef.current = onLoaded;
  const [state, setState] = useState<ThumbState>(() => {
    const cached = getCachedImage(todoId, path);
    return cached ? { status: 'ready', data: cached } : { status: 'loading' };
  });

  useEffect(() => {
    const cached = getCachedImage(todoId, path);
    if (cached) {
      setState({ status: 'ready', data: cached });
      onLoadedRef.current?.(path);
      return;
    }
    let cancelled = false;
    setState({ status: 'loading' });
    loadTodoImage(todoId, path)
      .then((data) => {
        if (cancelled) return;
        setState({ status: 'ready', data });
        onLoadedRef.current?.(path);
      })
      .catch((err) => {
        if (cancelled) return;
        setState({ status: 'error', error: String(err) });
      });
    return () => {
      cancelled = true;
    };
  }, [todoId, path, retryTick]);

  if (state.status === 'loading') {
    return (
      <div className={`timeline-thumb-skeleton${single ? ' single' : ''}`} aria-label="正在加载图片">
        <ImageIcon size={16} />
      </div>
    );
  }

  if (state.status === 'error' || !state.data) {
    return (
      <div className="timeline-thumb-fallback" title={state.error || '本地图片缓存已失效'}>
        <ImageOff size={13} />
        <span>图片缓存已失效</span>
        <button
          type="button"
          className="timeline-thumb-retry"
          title="重试加载"
          aria-label="重试加载图片"
          onClick={() => setRetryTick((n) => n + 1)}
        >
          <RotateCcw size={11} />
        </button>
      </div>
    );
  }

  return (
    <button
      type="button"
      className={`timeline-thumb${single ? ' single' : ''}`}
      onClick={() => onOpen(path)}
      title={`点击查看大图（${formatBytes(state.data.bytes)}）`}
      aria-label="点击查看大图"
    >
      <img src={state.data.dataUrl} alt="讨论附图" draggable={false} />
      <span className="timeline-thumb-zoom" aria-hidden="true">
        <ZoomIn size={13} />
      </span>
    </button>
  );
}

export function TimelineImageGallery({
  todoId,
  images,
  onOpen,
  onImageLoaded,
}: {
  todoId: string;
  images: string[];
  onOpen: (path: string) => void;
  onImageLoaded?: (path: string) => void;
}) {
  if (images.length === 0) return null;
  const single = images.length === 1;

  return (
    <div className={`timeline-images${single ? ' single' : ' grid'}`}>
      {images.map((path) => (
        <TimelineThumb
          key={path}
          todoId={todoId}
          path={path}
          single={single}
          onOpen={onOpen}
          onLoaded={onImageLoaded}
        />
      ))}
    </div>
  );
}

const MIN_ZOOM = 0.5;
const MAX_ZOOM = 5;

export function ImageLightbox({
  todoId,
  items,
  index,
  onChangeIndex,
  onClose,
}: {
  todoId: string;
  items: TimelineImageItem[];
  index: number | null;
  onChangeIndex: (next: number) => void;
  onClose: () => void;
}) {
  const active = index !== null && index >= 0 && index < items.length ? items[index] : null;
  const activePath = active?.path ?? null;
  const [retryTick, setRetryTick] = useState(0);
  const [state, setState] = useState<ThumbState>({ status: 'loading' });
  const [view, setView] = useState<{ zoom: number; offset: { x: number; y: number } }>({
    zoom: 1,
    offset: { x: 0, y: 0 },
  });
  const { zoom, offset } = view;
  const [dragging, setDragging] = useState(false);
  const [naturalSize, setNaturalSize] = useState<{ w: number; h: number } | null>(null);
  const backdropRef = useRef<HTMLDivElement | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);
  const prevIndexRef = useRef<number | null>(null);
  const prevTodoIdRef = useRef<string>(todoId);
  const dragRef = useRef<{
    pointerId: number;
    startX: number;
    startY: number;
    originX: number;
    originY: number;
    moved: boolean;
  } | null>(null);

  const resetView = useCallback(() => {
    setView({ zoom: 1, offset: { x: 0, y: 0 } });
  }, []);

  const stepZoom = useCallback((factor: number) => {
    setView((prev) => {
      const nextZoom = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, Number((prev.zoom * factor).toFixed(3))));
      return {
        zoom: nextZoom,
        offset: nextZoom <= 1 ? { x: 0, y: 0 } : prev.offset,
      };
    });
  }, []);

  const toggleFitOrActual = useCallback(() => {
    setView((prev) => {
      if (prev.zoom > 1.05) {
        return { zoom: 1, offset: { x: 0, y: 0 } };
      }
      const img = imgRef.current;
      if (img && img.naturalWidth > 0 && img.clientWidth > 0) {
        const oneToOne = img.naturalWidth / img.clientWidth;
        const target = oneToOne > 1.25 ? Math.min(MAX_ZOOM, oneToOne) : 2;
        return { zoom: Number(target.toFixed(3)), offset: prev.offset };
      }
      return { zoom: 2, offset: prev.offset };
    });
  }, []);

  // 打开灯箱时将焦点移入弹窗并关闭时还原，防止退格/删除等快捷键穿透到后台任务列表
  useEffect(() => {
    if (!activePath) return;
    const prevFocus = document.activeElement as HTMLElement | null;
    backdropRef.current?.focus({ preventScroll: true });
    return () => {
      dragRef.current = null;
      setDragging(false);
      prevFocus?.focus?.({ preventScroll: true });
    };
  }, [Boolean(activePath)]);

  useEffect(() => {
    // 切换图片或关闭时始终清理拖拽态，避免 Esc / 方向键打断拖拽导致 dragging 卡死
    dragRef.current = null;
    setDragging(false);

    if (!activePath || index === null) {
      prevIndexRef.current = null;
      return;
    }

    const isSameSlotUpgrade = prevIndexRef.current === index && prevTodoIdRef.current === todoId;
    prevIndexRef.current = index;
    prevTodoIdRef.current = todoId;

    if (!isSameSlotUpgrade) {
      resetView();
      setNaturalSize(null);
    }

    const cached = getCachedImage(todoId, activePath);
    if (cached) {
      setState({ status: 'ready', data: cached });
    } else {
      let cancelled = false;
      // 同一张图从缩略图静默升级为高清图时保留当前画面与缩放，加载完成后无缝替换，不闪回 loading
      if (!isSameSlotUpgrade) {
        setState({ status: 'loading' });
      }
      loadTodoImage(todoId, activePath)
        .then((data) => {
          if (!cancelled) setState({ status: 'ready', data });
        })
        .catch((err) => {
          if (!cancelled && !isSameSlotUpgrade) setState({ status: 'error', error: String(err) });
        });
      return () => {
        cancelled = true;
      };
    }
  }, [todoId, activePath, index, retryTick, resetView]);

  useEffect(() => {
    const el = backdropRef.current;
    if (!el || !activePath) return;
    const onWheel = (e: WheelEvent) => {
      e.preventDefault();
      if (e.deltaY === 0) return;
      stepZoom(e.deltaY < 0 ? 1.18 : 1 / 1.18);
    };
    el.addEventListener('wheel', onWheel, { passive: false });
    return () => el.removeEventListener('wheel', onWheel);
  }, [activePath, stepZoom]);

  // 预加载相邻图片，切换时零等待
  useEffect(() => {
    if (index === null || items.length <= 1) return;
    const neighbors = [index - 1, index + 1].filter((i) => i >= 0 && i < items.length);
    for (const i of neighbors) {
      void loadTodoImage(todoId, items[i].path).catch(() => {});
    }
  }, [todoId, items, index]);

  useEffect(() => {
    if (!active || index === null) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        onClose();
        return;
      }
      if (e.key === 'Tab') {
        const container = backdropRef.current;
        if (container) {
          const focusables = Array.from(
            container.querySelectorAll<HTMLElement>('button:not(:disabled), [tabindex]:not([tabindex="-1"])'),
          );
          if (focusables.length > 0) {
            const first = focusables[0];
            const last = focusables[focusables.length - 1];
            const cur = document.activeElement as HTMLElement | null;
            if (e.shiftKey && (cur === first || cur === container)) {
              e.preventDefault();
              last.focus();
            } else if (!e.shiftKey && cur === last) {
              e.preventDefault();
              first.focus();
            }
          } else {
            e.preventDefault();
          }
        }
        return;
      }
      if (e.key === 'Backspace' || e.key === 'Delete') {
        // 拦截退格/删除键，防止大图预览期间误触发后台任务列表的批量永久删除
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (e.key === 'ArrowLeft' && items.length > 1) {
        e.preventDefault();
        e.stopPropagation();
        onChangeIndex((index - 1 + items.length) % items.length);
      } else if (e.key === 'ArrowRight' && items.length > 1) {
        e.preventDefault();
        e.stopPropagation();
        onChangeIndex((index + 1) % items.length);
      } else if (e.key === '+' || e.key === '=') {
        e.preventDefault();
        e.stopPropagation();
        stepZoom(1.25);
      } else if (e.key === '-') {
        e.preventDefault();
        e.stopPropagation();
        stepZoom(0.8);
      } else if (e.key === '0') {
        e.preventDefault();
        e.stopPropagation();
        resetView();
      }
    };
    document.addEventListener('keydown', onKeyDown, true);
    return () => document.removeEventListener('keydown', onKeyDown, true);
  }, [active, index, items.length, onChangeIndex, onClose, stepZoom, resetView]);

  if (!active || index === null) return null;

  const canNav = items.length > 1;
  const senderLabel = active.senderLabel;

  return createPortal(
    <div
      ref={backdropRef}
      className="lightbox-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="图片大图预览"
      tabIndex={-1}
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div className="lightbox-bar" onMouseDown={(e) => e.stopPropagation()}>
        <div className="lightbox-meta">
          <span className="lightbox-sender">{senderLabel}</span>
          <span className="lightbox-sep">·</span>
          <span>{formatDateTime(active.msgTime)}</span>
          {canNav && (
            <>
              <span className="lightbox-sep">·</span>
              <span className="mono">
                {index + 1} / {items.length}
              </span>
            </>
          )}
          {naturalSize && (
            <>
              <span className="lightbox-sep">·</span>
              <span className="mono">
                {naturalSize.w}×{naturalSize.h}
              </span>
            </>
          )}
          {state.data && (
            <>
              <span className="lightbox-sep">·</span>
              <span className="mono">{formatBytes(state.data.bytes)}</span>
            </>
          )}
        </div>

        <div className="lightbox-tools">
          <button
            type="button"
            className="lightbox-btn"
            title="缩小 (-)"
            aria-label="缩小"
            disabled={zoom <= MIN_ZOOM}
            onClick={() => stepZoom(0.8)}
          >
            <ZoomOut size={15} />
          </button>
          <span className="lightbox-zoom-pct mono">{Math.round(zoom * 100)}%</span>
          <button
            type="button"
            className="lightbox-btn"
            title="放大 (+)"
            aria-label="放大"
            disabled={zoom >= MAX_ZOOM}
            onClick={() => stepZoom(1.25)}
          >
            <ZoomIn size={15} />
          </button>
          <button
            type="button"
            className="lightbox-btn"
            title={zoom > 1.05 ? '适应窗口 (0)' : '查看原尺寸'}
            aria-label={zoom > 1.05 ? '适应窗口' : '查看原尺寸'}
            onClick={toggleFitOrActual}
          >
            <Maximize2 size={14} />
          </button>
          <button type="button" className="lightbox-btn" title="关闭 (Esc)" aria-label="关闭预览" onClick={onClose}>
            <X size={16} />
          </button>
        </div>
      </div>

      {canNav && (
        <button
          type="button"
          className="lightbox-nav prev"
          title="上一张 (←)"
          aria-label="上一张"
          onMouseDown={(e) => e.stopPropagation()}
          onClick={() => onChangeIndex((index - 1 + items.length) % items.length)}
        >
          <ChevronLeft size={22} />
        </button>
      )}

      <div
        className="lightbox-stage"
        onMouseDown={(e) => {
          if (e.target === e.currentTarget) onClose();
        }}
      >
        {state.status === 'loading' && (
          <div className="lightbox-status">
            <ImageIcon size={20} />
            <span>正在加载原图...</span>
          </div>
        )}
        {state.status === 'error' && (
          <div className="lightbox-status error" onMouseDown={(e) => e.stopPropagation()}>
            <ImageOff size={20} />
            <span>{state.error || '本地图片缓存已失效，无法预览'}</span>
            <button type="button" className="lightbox-retry-btn" onClick={() => setRetryTick((n) => n + 1)}>
              <RotateCcw size={12} />
              重试
            </button>
          </div>
        )}
        {state.status === 'ready' && state.data && (
          <img
            ref={imgRef}
            src={state.data.dataUrl}
            alt="讨论大图预览"
            draggable={false}
            className={`lightbox-img${zoom > 1 ? ' zoomed' : ''}${dragging ? ' dragging' : ''}`}
            style={{
              transform: `translate3d(${offset.x}px, ${offset.y}px, 0) scale(${zoom})`,
            }}
            onLoad={(e) => {
              const el = e.currentTarget;
              if (el.naturalWidth && el.naturalHeight) {
                setNaturalSize({ w: el.naturalWidth, h: el.naturalHeight });
              }
            }}
            onPointerDown={(e) => {
              if (e.button !== 0) return;
              e.stopPropagation();
              dragRef.current = {
                pointerId: e.pointerId,
                startX: e.clientX,
                startY: e.clientY,
                originX: offset.x,
                originY: offset.y,
                moved: false,
              };
              if (zoom > 1) {
                e.currentTarget.setPointerCapture(e.pointerId);
                setDragging(true);
              }
            }}
            onPointerMove={(e) => {
              const d = dragRef.current;
              if (!d || d.pointerId !== e.pointerId) return;
              const dx = e.clientX - d.startX;
              const dy = e.clientY - d.startY;
              if (Math.abs(dx) > 4 || Math.abs(dy) > 4) {
                d.moved = true;
              }
              if (zoom > 1) {
                setView((prev) => ({ ...prev, offset: { x: d.originX + dx, y: d.originY + dy } }));
              }
            }}
            onPointerUp={(e) => {
              const d = dragRef.current;
              dragRef.current = null;
              setDragging(false);
              if (e.currentTarget.hasPointerCapture(e.pointerId)) {
                e.currentTarget.releasePointerCapture(e.pointerId);
              }
              if (d && !d.moved) {
                toggleFitOrActual();
              }
            }}
            onPointerCancel={() => {
              dragRef.current = null;
              setDragging(false);
            }}
          />
        )}
      </div>

      {canNav && (
        <button
          type="button"
          className="lightbox-nav next"
          title="下一张 (→)"
          aria-label="下一张"
          onMouseDown={(e) => e.stopPropagation()}
          onClick={() => onChangeIndex((index + 1) % items.length)}
        >
          <ChevronRight size={22} />
        </button>
      )}
    </div>,
    document.body,
  );
}
