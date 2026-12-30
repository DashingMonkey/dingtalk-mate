import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';
import {
  animatePopoverEnter,
  animatePopoverExit,
  cancelAnimations,
  computeFloatingMenuLayout,
  finishAnimations,
  registerPortalOwner,
  scrollChildIntoView,
  usePresence,
  type FloatingMenuLayout,
} from '../motion';
import { ScrollArea } from './ScrollArea';

export type SelectOption = { value: string; label: string; description?: string };

/**
 * 自绘下拉选择框（移植自 Collate）：
 * - 基于 Portal + `popover="manual"` 升入 Top Layer，避免被模态框或滚动区域裁切；
 * - 视口碰撞感知自动上翻、角点展开与选项错峰入场、平滑滑动悬浮指示胶囊、完整键盘导航。
 */
export function Select({
  value,
  onChange,
  options,
  variant = '',
  className = '',
  ariaLabel,
  title,
  placeholder,
  disabled,
}: {
  value: string;
  onChange: (value: string) => void;
  options: SelectOption[];
  variant?: 'ghost' | 'scope' | 'block' | 'mini' | '';
  className?: string;
  ariaLabel?: string;
  title?: string;
  placeholder?: string;
  disabled?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const [layout, setLayout] = useState<FloatingMenuLayout | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const hoverPillRef = useRef<HTMLSpanElement>(null);
  const viaKeyboardRef = useRef(false);
  const layoutRef = useRef<FloatingMenuLayout | null>(null);
  const syncLayoutRef = useRef<() => FloatingMenuLayout | null>(() => null);
  const animsRef = useRef<Animation[]>([]);
  const genRef = useRef(0);
  const activeRef = useRef(active);
  activeRef.current = active;
  const optionsRef = useRef(options);
  optionsRef.current = options;
  const { mounted, finishExit } = usePresence(open, 240);
  const selected = options.find((o) => o.value === value);
  const label = selected?.label ?? placeholder ?? '';

  const closeMenu = useCallback((returnFocus = false, viaKeyboard = false) => {
    viaKeyboardRef.current = viaKeyboard;
    setOpen(false);
    if (returnFocus) {
      window.requestAnimationFrame(() => triggerRef.current?.focus({ preventScroll: true }));
    }
  }, []);

  const choose = useCallback(
    (v: string, viaKeyboard = false) => {
      onChange(v);
      closeMenu(viaKeyboard, viaKeyboard);
    },
    [onChange, closeMenu],
  );
  const chooseRef = useRef(choose);
  chooseRef.current = choose;

  const syncLayout = useCallback(() => {
    const trigger = triggerRef.current;
    if (!trigger) return null;
    const triggerRect = trigger.getBoundingClientRect();
    const menu = menuRef.current;
    const list = listRef.current;
    const measured = menu
      ? {
          width: menu.offsetWidth || menu.scrollWidth,
          height: (list ? list.scrollHeight : menu.scrollHeight) + 2,
        }
      : { width: triggerRect.width, height: Math.min(280, options.length * 34 + 10) };
    const next = computeFloatingMenuLayout(
      triggerRect,
      { width: window.innerWidth, height: window.innerHeight },
      measured,
      {
        align: variant === 'scope' ? 'right' : 'left',
        matchTriggerWidth: variant === 'block',
        minWidth: variant === 'scope' ? 180 : variant === 'ghost' ? 240 : triggerRect.width,
        maxWidth: variant === 'ghost' ? 360 : 340,
      },
    );
    layoutRef.current = next;
    setLayout((prev) =>
      prev &&
      prev.left === next.left &&
      prev.top === next.top &&
      prev.bottom === next.bottom &&
      prev.width === next.width &&
      prev.minWidth === next.minWidth &&
      prev.maxWidth === next.maxWidth &&
      prev.maxHeight === next.maxHeight &&
      prev.transformOrigin === next.transformOrigin
        ? prev
        : next,
    );
    return next;
  }, [variant, options.length]);
  syncLayoutRef.current = syncLayout;

  useEffect(() => {
    if (disabled && open) closeMenu(false, false);
  }, [disabled, open, closeMenu]);

  useEffect(() => {
    if (!open) return;
    setActive((prev) => {
      if (options.length === 0) return 0;
      return prev >= options.length ? options.length - 1 : prev;
    });
  }, [open, options.length]);

  useEffect(() => {
    if (!open) return;
    // 在捕获阶段监听外部点击：点击外层模态框遮罩时仅收起下拉，避免误关整个设置/关联弹窗。
    const onDocMouseDown = (e: MouseEvent) => {
      const target = e.target as Node;
      if (rootRef.current?.contains(target) || menuRef.current?.contains(target)) return;
      const labels = triggerRef.current?.labels;
      if (labels && Array.from(labels).some((lbl) => lbl.contains(target))) return;
      if (target instanceof Element && target.classList.contains('modal-backdrop')) {
        e.stopPropagation();
      }
      closeMenu(false, false);
    };
    // 在捕获阶段统一处理打开态键盘导航与 Escape，兼顾 macOS WKWebView 按钮未聚焦场景，
    // 且防止 Escape 冒泡关闭外层模态框。
    const onKeyDownCapture = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        e.stopImmediatePropagation();
        closeMenu(true, true);
      } else if (e.key === 'ArrowDown') {
        e.preventDefault();
        e.stopPropagation();
        const len = optionsRef.current.length;
        if (len > 0) setActive((a) => (a + 1) % len);
      } else if (e.key === 'ArrowUp') {
        e.preventDefault();
        e.stopPropagation();
        const len = optionsRef.current.length;
        if (len > 0) setActive((a) => (a - 1 + len) % len);
      } else if (e.key === 'Home') {
        e.preventDefault();
        e.stopPropagation();
        if (optionsRef.current.length > 0) setActive(0);
      } else if (e.key === 'End') {
        e.preventDefault();
        e.stopPropagation();
        if (optionsRef.current.length > 0) setActive(optionsRef.current.length - 1);
      } else if (e.key === 'Enter' || e.key === ' ') {
        const ae = document.activeElement;
        if (!ae || ae === document.body || rootRef.current?.contains(ae) || menuRef.current?.contains(ae)) {
          e.preventDefault();
          e.stopPropagation();
          const item = optionsRef.current[activeRef.current];
          if (item) chooseRef.current(item.value, true);
        }
      } else if (e.key === 'Tab') {
        closeMenu(false, true);
      }
    };
    const onScroll = (e: Event) => {
      const trigger = triggerRef.current;
      if (!trigger) return;
      const target = e.target;
      if (menuRef.current?.contains(target as Node)) return;
      const isAncestorScroll =
        target === document || target === window || (target instanceof Node && target.contains(trigger));
      if (!isAncestorScroll) return;
      const rect = trigger.getBoundingClientRect();
      const clipRect = target instanceof Element ? target.getBoundingClientRect() : null;
      const clipTop = clipRect ? Math.max(0, clipRect.top) : 0;
      const clipBottom = clipRect ? Math.min(window.innerHeight, clipRect.bottom) : window.innerHeight;
      const clipLeft = clipRect ? Math.max(0, clipRect.left) : 0;
      const clipRight = clipRect ? Math.min(window.innerWidth, clipRect.right) : window.innerWidth;
      if (rect.top < clipTop || rect.bottom > clipBottom || rect.left < clipLeft || rect.right > clipRight) {
        closeMenu(false, false);
        return;
      }
      syncLayout();
    };
    const onResize = () => {
      syncLayout();
    };
    document.addEventListener('mousedown', onDocMouseDown, true);
    window.addEventListener('keydown', onKeyDownCapture, true);
    window.addEventListener('resize', onResize);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      document.removeEventListener('mousedown', onDocMouseDown, true);
      window.removeEventListener('keydown', onKeyDownCapture, true);
      window.removeEventListener('resize', onResize);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [open, closeMenu, syncLayout]);

  useLayoutEffect(() => {
    if (!mounted) return;
    const menu = menuRef.current;
    if (!menu) return;
    registerPortalOwner(menu, rootRef.current);

    if (open && typeof menu.showPopover === 'function') {
      try {
        if (!menu.matches(':popover-open')) menu.showPopover();
      } catch {
        /* 退化为普通 fixed 定位 */
      }
    }

    const myGen = ++genRef.current;
    cancelAnimations(animsRef.current);

    if (open) {
      const pos = syncLayoutRef.current();
      const originX = pos?.alignRight ? 4 : -4;
      const originY = pos?.placement === 'top' ? 6 : -6;
      animsRef.current = animatePopoverEnter(menu, {
        viaKeyboard: viaKeyboardRef.current,
        originX,
        originY,
        itemSelector: '.xselect-item',
      });
    } else {
      const pos = layoutRef.current;
      const originX = pos?.alignRight ? 4 : -4;
      const originY = pos?.placement === 'top' ? 5 : -5;
      const anims = animatePopoverExit(menu, {
        viaKeyboard: viaKeyboardRef.current,
        originX,
        originY,
      });
      animsRef.current = anims;
      const cleanup = () => {
        if (genRef.current !== myGen) return;
        if (typeof menu.hidePopover === 'function') {
          try {
            if (menu.matches(':popover-open')) menu.hidePopover();
          } catch {
            /* 忽略已关闭状态 */
          }
        }
        finishExit();
      };
      if (anims.length === 0) cleanup();
      else void finishAnimations(anims).then(cleanup);
    }

    return () => {
      if (!open) cancelAnimations(animsRef.current);
      registerPortalOwner(menu, null);
    };
  }, [open, mounted, finishExit]);

  const syncHoverPill = useCallback((idx: number) => {
    const list = listRef.current;
    const pill = hoverPillRef.current;
    if (!list || !pill) return;
    const item = list.querySelectorAll<HTMLElement>('.xselect-item')[idx];
    if (!item || item.classList.contains('selected')) {
      pill.style.opacity = '0';
      return;
    }
    pill.style.opacity = '1';
    pill.style.height = `${item.offsetHeight}px`;
    pill.style.transform = `translate3d(0, ${item.offsetTop}px, 0)`;
  }, []);

  useEffect(() => {
    if (!open) return;
    const list = listRef.current;
    const item = list?.querySelectorAll<HTMLElement>('.xselect-item')[active] ?? null;
    scrollChildIntoView(list, item);
    syncHoverPill(active);
  }, [open, active, syncHoverPill]);

  function openMenu(viaKeyboard: boolean) {
    if (disabled) return;
    viaKeyboardRef.current = viaKeyboard;
    setActive(
      Math.max(
        0,
        options.findIndex((o) => o.value === value),
      ),
    );
    syncLayout();
    setOpen(true);
  }

  function onTriggerKeyDown(e: React.KeyboardEvent) {
    if (disabled || open || e.nativeEvent.isComposing) return;
    if (['ArrowDown', 'ArrowUp', 'Enter', ' '].includes(e.key)) {
      e.preventDefault();
      openMenu(true);
    }
  }

  return (
    <div ref={rootRef} className={`xselect ${variant} ${open ? 'open' : ''} ${className}`.trim()} title={title}>
      <button
        ref={triggerRef}
        type="button"
        className="xselect-btn"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-label={ariaLabel}
        disabled={disabled}
        onClick={(e) => (open ? closeMenu(false, e.detail === 0) : openMenu(e.detail === 0))}
        onKeyDown={onTriggerKeyDown}
      >
        <span className="xselect-value">{label}</span>
        <ChevronDown size={13} className="xselect-chev" aria-hidden="true" />
      </button>
      {mounted &&
        createPortal(
          <div
            ref={menuRef}
            popover="manual"
            className={`xselect-menu is-portaled js-motion ${variant}`.trim()}
            role="listbox"
            inert={!open}
            style={
              layout
                ? {
                    left: layout.left,
                    ...(layout.top !== undefined ? { top: layout.top } : {}),
                    ...(layout.bottom !== undefined ? { bottom: layout.bottom } : {}),
                    ...(layout.width !== undefined ? { width: layout.width } : {}),
                    minWidth: layout.minWidth,
                    maxWidth: layout.maxWidth,
                    maxHeight: layout.maxHeight,
                    transformOrigin: layout.transformOrigin,
                  }
                : undefined
            }
          >
            <ScrollArea
              layout="grow"
              viewportRef={listRef}
              viewportClassName="xselect-list has-hover-pill"
              viewportProps={{
                onMouseLeave: () => {
                  if (hoverPillRef.current) hoverPillRef.current.style.opacity = '0';
                },
              }}
            >
              <span ref={hoverPillRef} className="menu-hover-pill" aria-hidden="true" />
              {options.map((o, i) => (
                <button
                  type="button"
                  key={o.value}
                  role="option"
                  aria-selected={o.value === value}
                  className={`xselect-item ${o.value === value ? 'selected' : ''} ${i === active ? 'active' : ''}`}
                  onMouseEnter={() => {
                    setActive(i);
                    syncHoverPill(i);
                  }}
                  onClick={(e) => choose(o.value, e.detail === 0)}
                >
                  <span className="xitem-main">
                    {o.label}
                    {o.description && <small>{o.description}</small>}
                  </span>
                  <Check size={14} className="xcheck" aria-hidden="true" />
                </button>
              ))}
            </ScrollArea>
          </div>,
          // 若位于原生 showModal() <dialog> 内，须挂到该 dialog 子树中（避免被模态对话框标为 inert 不可点击），
          // 同时配合 popover="manual" 升入 Top Layer，确保不被弹窗 overflow 裁切。
          rootRef.current?.closest('dialog') ?? document.body,
        )}
    </div>
  );
}
