import { invoke, isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import type { ThemePref } from '../shared/api';
import type { RpcMethod } from '../shared/methods';
import { mockRpc } from './mock';

export type DesktopPlatform = 'darwin' | 'win32' | 'linux' | string;

export interface WindowState {
  platform: DesktopPlatform;
  maximized: boolean;
  fullScreen: boolean;
}

/** 同步推断当前操作系统，保证首帧前即可区分 macOS / Windows 标题栏布局。 */
export function detectPlatform(): DesktopPlatform {
  if (typeof navigator === 'undefined') return 'win32';
  const raw = `${navigator.platform || ''} ${navigator.userAgent || ''}`;
  if (/mac|darwin|iphone|ipad|ipod/i.test(raw)) return 'darwin';
  if (/win/i.test(raw)) return 'win32';
  return 'linux';
}

/** 统一的 RPC 入口：Tauri 内走原生 IPC；纯浏览器预览时用内存 mock。 */
export async function rpc<T>(method: RpcMethod, params?: unknown): Promise<T> {
  if (!isTauriRuntime()) {
    return mockRpc<T>(method, params);
  }
  return invoke<T>('dingtalkmate_rpc', { method, params: params ?? {} });
}

export function isTauriRuntime(): boolean {
  try {
    return isTauri();
  } catch {
    return false;
  }
}

/** 查询当前窗口状态与后端确认的平台标识。 */
export async function getWindowState(): Promise<WindowState> {
  const fallback: WindowState = {
    platform: detectPlatform(),
    maximized: false,
    fullScreen: false,
  };
  if (!isTauriRuntime()) return fallback;
  try {
    return await rpc<WindowState>('window.state');
  } catch {
    return fallback;
  }
}

/** 订阅窗口状态变更事件（最大化 / 全屏切换，用于 macOS 红绿灯左侧留白动态收起）。 */
export async function onWindowState(handler: (state: WindowState) => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  let active = true;
  let unlisten: (() => void) | undefined;
  void listen<WindowState>('dingtalkmate://window-state', (event) => {
    if (active && event.payload) handler(event.payload);
  })
    .then((fn) => {
      if (!active) fn();
      else unlisten = fn;
    })
    .catch(() => {});
  return () => {
    active = false;
    unlisten?.();
  };
}

/** 同步原生窗口外观（暗亮偏好、窗口底色与 Windows DWM 边框色）。 */
export async function syncNativeAppearance(theme: ThemePref, dark: boolean): Promise<void> {
  if (!isTauriRuntime()) return;
  try {
    await rpc('window.setAppearance', { theme, dark });
  } catch {
    // 忽略非桌面环境或旧内核不支持的情况
  }
}

/** 订阅后端变更事件（采集到新待办 / 检测完成）；返回取消订阅函数。 */
export async function onChanged(handler: () => void): Promise<() => void> {
  if (!isTauriRuntime()) return () => {};
  let active = true;
  let unlisten: (() => void) | undefined;
  void listen('dingtalkmate://changed', () => {
    if (active) handler();
  })
    .then((fn) => {
      if (!active) fn();
      else unlisten = fn;
    })
    .catch(() => {});
  return () => {
    active = false;
    unlisten?.();
  };
}

/** 首帧后唤出窗口并聚焦（窗口在 tauri.conf.json 中为 visible: false）。 */
export async function revealWindow(): Promise<void> {
  if (!isTauriRuntime()) return;
  try {
    await rpc('window.show');
  } catch {
    // 忽略：Rust setup 也会 show 一次
  }
}
