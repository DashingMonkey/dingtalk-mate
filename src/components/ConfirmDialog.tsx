import { useCallback, useEffect, useId, useRef, useState } from 'react';
import { AlertTriangle, X } from 'lucide-react';
import { useModalDialog } from '../dialog';
import { ScrollArea } from './ScrollArea';

export interface ConfirmDialogOptions {
  title?: string;
  message: string;
  confirmLabel?: string;
  cancelLabel?: string;
  tone?: 'danger' | 'warning' | 'default';
}

interface PendingConfirm {
  id: number;
  options: ConfirmDialogOptions;
  resolve: (confirmed: boolean) => void;
}

type Listener = (current: PendingConfirm | null) => void;

const queue: PendingConfirm[] = [];
const listeners = new Set<Listener>();
let nextConfirmId = 1;

function emitCurrent(): void {
  const current = queue[0] ?? null;
  for (const listener of listeners) {
    listener(current);
  }
}

function settleById(id: number, confirmed: boolean): void {
  const idx = queue.findIndex((entry) => entry.id === id);
  if (idx === -1) return;
  const [finished] = queue.splice(idx, 1);
  emitCurrent();
  finished.resolve(confirmed);
}

/**
 * 应用内异步确认弹窗（参考 Collate），替代浏览器原生 `window.confirm()`：
 * - 在 macOS WKWebView 下 `window.confirm()` 表现异常，在 Windows/浏览器下为浏览器原生样式；
 * - 基于原生 `<dialog>` Top-Layer，跨平台样式统一且自动堆叠在任意现有弹窗之上；
 * - 连续调用按队列顺序弹出，关闭 / Esc / 遮罩点击统一解析为 `false`。
 */
export function confirmDialog(options: ConfirmDialogOptions): Promise<boolean> {
  return new Promise<boolean>((resolve) => {
    queue.push({
      id: nextConfirmId++,
      options,
      resolve,
    });
    if (queue.length === 1) {
      emitCurrent();
    }
  });
}

function ConfirmDialogView({
  item,
  onSettle,
}: {
  item: PendingConfirm;
  onSettle: (id: number, confirmed: boolean) => void;
}) {
  const titleId = useId();
  const descId = useId();
  const ref = useRef<HTMLDialogElement>(null);
  const settledRef = useRef(false);
  const deliveredRef = useRef(false);
  const pendingOutcomeRef = useRef<boolean | null>(null);
  const backdropMouseDownRef = useRef(false);
  const { requestClose } = useModalDialog(ref, {
    initialFocusSelector: '[data-modal-safe-action]',
    contentSelector: '.confirm-dialog-body, .confirm-dialog-foot',
  });

  const deliver = useCallback(
    (confirmed: boolean) => {
      if (deliveredRef.current) return;
      deliveredRef.current = true;
      onSettle(item.id, confirmed);
    },
    [item.id, onSettle],
  );

  const finish = useCallback(
    (confirmed: boolean) => {
      if (settledRef.current) return;
      settledRef.current = true;
      pendingOutcomeRef.current = confirmed;
      requestClose(() => deliver(confirmed));
    },
    [deliver, requestClose],
  );

  // 若退场动画中途视图意外卸载，兜底结算对应 Promise，杜绝永久悬空。
  useEffect(() => {
    return () => {
      if (!deliveredRef.current) {
        deliveredRef.current = true;
        onSettle(item.id, pendingOutcomeRef.current ?? false);
      }
    };
  }, [item.id, onSettle]);

  // 在 window 捕获阶段拦截 Escape，确保关闭确认框时不会把下层弹窗（如设置页）一并关掉。
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      finish(false);
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [finish]);

  const { title, message, confirmLabel, cancelLabel, tone = 'danger' } = item.options;
  const resolvedTitle = title || '请确认操作';
  const resolvedConfirm = confirmLabel || '确定';
  const resolvedCancel = cancelLabel || '取消';
  const confirmBtnClass = tone === 'danger' ? 'btn danger' : 'btn primary';

  return (
    <dialog
      ref={ref}
      tabIndex={-1}
      role="alertdialog"
      aria-modal="true"
      className="confirm-dialog"
      aria-labelledby={titleId}
      aria-describedby={descId}
      onCancel={(event) => {
        event.preventDefault();
        finish(false);
      }}
      onMouseDown={(event) => {
        backdropMouseDownRef.current = event.target === event.currentTarget;
      }}
      onClick={(event) => {
        const hitBackdrop = backdropMouseDownRef.current && event.target === event.currentTarget;
        backdropMouseDownRef.current = false;
        if (hitBackdrop) finish(false);
      }}
    >
      <header className="confirm-dialog-head">
        <h2 id={titleId}>
          {tone !== 'default' && (
            <AlertTriangle
              size={15}
              className={tone === 'danger' ? 'confirm-dialog-danger-icon' : 'confirm-dialog-warn-icon'}
              aria-hidden="true"
            />
          )}
          <span>{resolvedTitle}</span>
        </h2>
        <button type="button" className="icon-btn sm" aria-label="关闭" onClick={() => finish(false)}>
          <X size={15} />
        </button>
      </header>
      <ScrollArea layout="grow" viewportClassName="confirm-dialog-body">
        <p id={descId} className="confirm-dialog-message">
          {message}
        </p>
      </ScrollArea>
      <footer className="confirm-dialog-foot">
        <button type="button" className="btn" data-modal-safe-action onClick={() => finish(false)}>
          {resolvedCancel}
        </button>
        <button type="button" className={confirmBtnClass} onClick={() => finish(true)}>
          {resolvedConfirm}
        </button>
      </footer>
    </dialog>
  );
}

/** 全局确认弹窗宿主，在 App 根部挂载一次即可承载所有 `confirmDialog()` 调用。 */
export function ConfirmDialogHost() {
  const [current, setCurrent] = useState<PendingConfirm | null>(() => queue[0] ?? null);

  useEffect(() => {
    listeners.add(setCurrent);
    setCurrent(queue[0] ?? null);
    return () => {
      listeners.delete(setCurrent);
      queueMicrotask(() => {
        if (listeners.size === 0 && queue.length > 0) {
          const orphaned = queue.splice(0, queue.length);
          for (const entry of orphaned) entry.resolve(false);
        }
      });
    };
  }, []);

  if (!current) return null;
  return <ConfirmDialogView key={current.id} item={current} onSettle={settleById} />;
}
