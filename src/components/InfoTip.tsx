import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Info } from 'lucide-react';

interface TooltipCoords {
  left: number;
  top: number;
}

const VIEWPORT_MARGIN = 8;
const TOOLTIP_OFFSET = 6;
const ESTIMATED_WIDTH = 268;

function clampCoords(anchor: DOMRect, width: number, height: number): TooltipCoords {
  const left = Math.max(VIEWPORT_MARGIN, Math.min(anchor.left, window.innerWidth - width - VIEWPORT_MARGIN));
  const fitsBelow = anchor.bottom + TOOLTIP_OFFSET + height <= window.innerHeight - VIEWPORT_MARGIN;
  const top =
    fitsBelow || anchor.top < height + TOOLTIP_OFFSET + VIEWPORT_MARGIN
      ? Math.min(
          anchor.bottom + TOOLTIP_OFFSET,
          Math.max(VIEWPORT_MARGIN, window.innerHeight - height - VIEWPORT_MARGIN),
        )
      : Math.max(VIEWPORT_MARGIN, anchor.top - height - TOOLTIP_OFFSET);
  return { left, top };
}

/**
 * 轻量悬停/键盘聚焦帮助提示（参考 Collate InfoTip）。
 * 使用 popover="manual" 进入浏览器 Top Layer，确保在模态框之上正常显示，不被遮挡或裁切。
 */
export function InfoTip({ text }: { text: string }) {
  const id = useId();
  const triggerRef = useRef<HTMLSpanElement>(null);
  const tooltipRef = useRef<HTMLSpanElement>(null);
  const [open, setOpen] = useState(false);
  const [coords, setCoords] = useState<TooltipCoords>({ left: VIEWPORT_MARGIN, top: VIEWPORT_MARGIN });

  function show(target: HTMLElement) {
    const bounds = target.getBoundingClientRect();
    setCoords({
      left: Math.max(
        VIEWPORT_MARGIN,
        Math.min(bounds.left, window.innerWidth - ESTIMATED_WIDTH - VIEWPORT_MARGIN),
      ),
      top: bounds.bottom + TOOLTIP_OFFSET,
    });
    setOpen(true);
  }

  useLayoutEffect(() => {
    if (!open) return;
    const node = tooltipRef.current;
    const trigger = triggerRef.current;
    if (!node || !trigger) return;
    if (typeof node.showPopover === 'function') {
      try {
        if (!node.matches(':popover-open')) node.showPopover();
      } catch {
        /* 退化为普通 fixed 定位 */
      }
    }
    const anchor = trigger.getBoundingClientRect();
    const box = node.getBoundingClientRect();
    if (box.width > 0 && box.height > 0) {
      setCoords(clampCoords(anchor, box.width, box.height));
    }
    return () => {
      if (typeof node.hidePopover === 'function') {
        try {
          if (node.matches(':popover-open')) node.hidePopover();
        } catch {
          /* 节点已断开或关闭 */
        }
      }
    };
  }, [open, text]);

  useEffect(() => {
    if (!open) return;
    const hide = () => setOpen(false);
    window.addEventListener('scroll', hide, true);
    window.addEventListener('resize', hide);
    return () => {
      window.removeEventListener('scroll', hide, true);
      window.removeEventListener('resize', hide);
    };
  }, [open]);

  return (
    <span
      ref={triggerRef}
      className="info-tip"
      tabIndex={0}
      role="img"
      aria-label={text}
      aria-describedby={open ? id : undefined}
      onClick={(event) => {
        event.preventDefault();
        event.stopPropagation();
      }}
      onMouseEnter={(event) => show(event.currentTarget)}
      onMouseLeave={(event) => {
        if (document.activeElement !== event.currentTarget) setOpen(false);
      }}
      onFocus={(event) => show(event.currentTarget)}
      onBlur={() => setOpen(false)}
      onKeyDown={(event) => {
        if (event.key === 'Escape' && open) {
          event.preventDefault();
          event.stopPropagation();
          setOpen(false);
        }
      }}
    >
      <Info size={13} aria-hidden="true" />
      {open &&
        createPortal(
          <span
            ref={tooltipRef}
            id={id}
            role="tooltip"
            popover="manual"
            className="info-tooltip"
            style={coords}
          >
            {text}
          </span>,
          document.body,
        )}
    </span>
  );
}
