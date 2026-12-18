/**
 * 右下角通知栈的数据模型与纯函数（参考 Collate）。
 *
 * 固定右下角、同内容合并计数、悬浮暂停计时、错误停留更久；
 * 计时与动效在 `components/Toasts.tsx`，全局状态在 `state.ts`。
 */
export type ToastTone = 'info' | 'success' | 'error' | 'warning';

export interface ToastAction {
  label: string;
  run: () => void;
}

export interface ToastOptions {
  title?: string;
  /** 自动消失时间（毫秒）；0 表示常驻，直到用户关闭或代码主动关闭。 */
  ttl?: number;
  action?: ToastAction;
}

export interface Toast {
  id: string;
  tone: ToastTone;
  title?: string;
  message: string;
  /** 相同内容重复出现的次数，>1 时界面显示计数。 */
  count: number;
  /** 创建（或最近一次合并）时间，用于重置自动消失计时。 */
  createdAt: number;
  /** 0 表示常驻。 */
  ttl: number;
  action?: ToastAction;
}

/** 同时最多保留的条数；超出时优先丢弃最旧的临时提示。 */
export const TOAST_LIMIT = 4;

/** 错误要留够读一条报错的时间；成功提示不需要。 */
export function defaultTtl(tone: ToastTone) {
  if (tone === 'error') return 9000;
  if (tone === 'warning') return 5000;
  return 2800;
}

export function toastId(tone: ToastTone, message: string, title?: string) {
  return `${tone}:${title ?? ''}:${message}`;
}

export function createToast(
  tone: ToastTone,
  message: string,
  options: ToastOptions = {},
  now = Date.now(),
): Toast {
  return {
    id: toastId(tone, message, options.title),
    tone,
    title: options.title,
    message,
    count: 1,
    createdAt: now,
    ttl: Math.max(0, options.ttl ?? defaultTtl(tone)),
    action: options.action,
  };
}

/**
 * 追加一条通知。同 id 时保留原位置、计数加一并刷新时间，避免轮询把同一错误堆成一片。
 * 常驻提示不会被临时提示挤掉，除非清一色都是常驻。
 */
export function pushToast(list: Toast[], next: Toast, limit = TOAST_LIMIT): Toast[] {
  const index = list.findIndex((toast) => toast.id === next.id);
  if (index >= 0) {
    const merged = [...list];
    merged[index] = { ...next, count: list[index].count + 1 };
    return merged;
  }
  const items = [...list, next];
  while (items.length > limit) {
    const drop = items.findIndex((toast) => toast.ttl > 0);
    items.splice(drop >= 0 ? drop : 0, 1);
  }
  return items;
}

export function dropToast(list: Toast[], id: string): Toast[] {
  return list.some((toast) => toast.id === id) ? list.filter((toast) => toast.id !== id) : list;
}
