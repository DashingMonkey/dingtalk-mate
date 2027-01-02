import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  Ban,
  CheckCircle2,
  ChevronDown,
  ClipboardCheck,
  Code2,
  Compass,
  Copy,
  FileDown,
  GitMerge,
  Image as ImageIcon,
  MessageSquare,
  MoreHorizontal,
  RotateCcw,
  ShieldCheck,
  Square,
  Terminal,
  Trash2,
} from 'lucide-react';
import { isTauriRuntime, rpc } from '../bridge';
import {
  INTENT_META,
  canFallbackProjects,
  formatDateTime,
  formatDuration,
  formatRelativeTime,
  formatTime,
  isActiveStatus,
  isRunningStatus,
  sourceLabel,
  todoHasLinkedProject,
  triggerLabel,
} from '../lib';
import { type DraftSaveOutcome, registerActiveDraftFlusher, saveDraftOutcome, useApp } from '../state';
import { normalizeUsage } from '../usage';
import type { AuditExportResult, Todo } from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { MarkdownText } from './MarkdownText';
import { ProjectPicker } from './ProjectPicker';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { StatusPill } from './StatusPill';
import { ImageLightbox, TimelineImageGallery, type TimelineImageItem } from './TimelineImages';
import { TokenUsagePill } from './TokenUsagePill';

const REPLY_DEFAULT_MIN_HEIGHT = 220;
const REPLY_AUTO_MAX_HEIGHT = 440;
const ANALYZE_DISABLED_TIP = '当前未启用任务分析模型，请先在「设置 → 模型服务」中选择分析模型';

function getReplyPlaceholder(opts: {
  running: boolean;
  status: Todo['status'];
  neverAnalyzed: boolean;
  analyzeEnabled: boolean;
}): string {
  if (opts.running) return '正在生成回复...';
  if (opts.status === 'captured') {
    return opts.analyzeEnabled
      ? '当前未自动分析，可直接跟进并在上方标记完成，或点击「开始分析」'
      : '当前未启用任务分析模型（仅生成任务），可直接跟进并标记完成，或在「设置 → 模型服务」启用分析';
  }
  if (opts.status === 'stopped') {
    if (opts.neverAnalyzed) {
      return opts.analyzeEnabled
        ? '可选择关联项目或直接点击「开始分析」'
        : '当前未启用任务分析模型，可直接跟进并在上方标记完成';
    }
    return opts.analyzeEnabled
      ? '分析已停止，点击「重新分析」'
      : '分析已停止，可在「设置 → 模型服务」启用分析模型后重试';
  }
  return '可微调回复内容，失焦自动保存';
}

function getEmptyReportHint(opts: {
  running: boolean;
  status: Todo['status'];
  neverAnalyzed: boolean;
  analyzeEnabled: boolean;
  canAccessProjects: boolean;
}): string {
  if (opts.running) {
    return opts.canAccessProjects ? '正在分析上下文与关联资料...' : '正在分析对话上下文...';
  }
  if (opts.status === 'captured') {
    return opts.analyzeEnabled
      ? '尚未运行任务分析，可直接处理并在上方标记完成，或点击「开始分析」。'
      : '当前未启用任务分析模型（仅生成任务），可直接处理并在上方标记完成，或前往「设置 → 模型服务」启用分析模型。';
  }
  if (opts.status === 'stopped') {
    if (opts.neverAnalyzed) {
      return opts.analyzeEnabled
        ? '尚未运行任务分析，点击「开始分析」继续。'
        : '尚未运行任务分析，可在「设置 → 模型服务」启用分析模型后继续。';
    }
    return opts.analyzeEnabled
      ? '分析已停止，点击「重新分析」继续。'
      : '分析已停止，可在「设置 → 模型服务」启用分析模型后重新分析。';
  }
  return '暂无分析报告。';
}

export function TodoDetail({ todo, nowMs }: { todo: Todo; nowMs?: number }) {
  const copyText = useApp((s) => s.copyText);
  const completeTodo = useApp((s) => s.completeTodo);
  const voidTodo = useApp((s) => s.voidTodo);
  const stopTodo = useApp((s) => s.stopTodo);
  const recheckTodo = useApp((s) => s.recheckTodo);
  const deleteTodo = useApp((s) => s.deleteTodo);
  const auditEnabled = useApp((s) => s.settings.auditEnabled);
  const settings = useApp((s) => s.settings);
  const projects = useApp((s) => s.projects);
  const analyzeEnabled = useApp((s) => s.modelConfig.analyzeEnabled);
  const exportingTasks = useApp((s) => s.exportingTasks);
  const toast = useApp((s) => s.toast);

  const [draft, setDraft] = useState(todo.replyDraft ?? '');
  const [incomingServerDraft, setIncomingServerDraft] = useState<string | null>(null);
  const [subTab, setSubTab] = useState<'evidence' | 'timeline'>('evidence');
  const [lightboxIdx, setLightboxIdx] = useState<number | null>(null);
  const [loadedPaths, setLoadedPaths] = useState<Record<string, true>>({});
  const [busy, setBusy] = useState(false);
  const [traceOpen, setTraceOpen] = useState(false);
  const [recentContextOpen, setRecentContextOpen] = useState(false);
  const [moreMenuOpen, setMoreMenuOpen] = useState(false);
  const [moreMenuPos, setMoreMenuPos] = useState<{ top: number; right: number; maxHeight: number }>({
    top: 88,
    right: 20,
    maxHeight: 420,
  });
  const [exportRedact, setExportRedact] = useState(true);
  const [exportRedactProjects, setExportRedactProjects] = useState(false);
  const [exportingMode, setExportingMode] = useState<'save' | 'copy' | null>(null);
  const moreMenuId = useId();
  const moreWrapRef = useRef<HTMLDivElement | null>(null);
  const moreBtnRef = useRef<HTMLButtonElement | null>(null);
  const moreMenuRef = useRef<HTMLDivElement | null>(null);
  const replyTextareaRef = useRef<HTMLTextAreaElement | null>(null);
  const skipNextBlurRef = useRef(false);
  const skipBlurCleanupRef = useRef<(() => void) | null>(null);
  const unmountedRef = useRef(false);
  const confirmingDeleteRef = useRef(false);
  const busyRef = useRef(false);
  busyRef.current = busy;
  const exportingRef = useRef<'save' | 'copy' | null>(null);
  exportingRef.current = exportingMode;
  const lastAutoHeightRef = useRef<number | null>(null);
  const manuallyResizedRef = useRef(false);
  const dirtyRef = useRef(false);
  const deletedRef = useRef(false);
  const draftRef = useRef(todo.replyDraft ?? '');
  const lastServerDraftRef = useRef(todo.replyDraft ?? '');
  const inFlightFlushRef = useRef<{ value: string; promise: Promise<DraftSaveOutcome> } | null>(null);
  const todoIdRef = useRef(todo.id);
  todoIdRef.current = todo.id;
  const [autoFitTick, setAutoFitTick] = useState(0);

  const fitReplyHeight = useCallback(() => {
    const el = replyTextareaRef.current;
    if (!el || manuallyResizedRef.current) return;
    if (
      lastAutoHeightRef.current !== null &&
      el.offsetHeight > 0 &&
      Math.abs(el.offsetHeight - lastAutoHeightRef.current) > 4
    ) {
      manuallyResizedRef.current = true;
      return;
    }
    el.style.height = 'auto';
    const nextHeight = Math.min(REPLY_AUTO_MAX_HEIGHT, Math.max(REPLY_DEFAULT_MIN_HEIGHT, el.scrollHeight + 2));
    el.style.height = `${nextHeight}px`;
    lastAutoHeightRef.current = el.offsetHeight || nextHeight;
  }, []);

  useLayoutEffect(() => {
    fitReplyHeight();
  }, [todo.id, autoFitTick, fitReplyHeight]);

  useEffect(() => {
    const incoming = todo.replyDraft ?? '';
    if (incoming === lastServerDraftRef.current) return;
    if (!dirtyRef.current) {
      lastServerDraftRef.current = incoming;
      draftRef.current = incoming;
      setDraft(incoming);
      setIncomingServerDraft(null);
      setAutoFitTick((n) => n + 1);
    } else if (incoming && incoming !== draftRef.current) {
      // 用户草稿处于脏态时后台 AI 生成了新版回复：提示用户选择，绝不静默覆盖或掩盖
      setIncomingServerDraft(incoming);
    } else if (incoming === draftRef.current) {
      lastServerDraftRef.current = incoming;
      dirtyRef.current = false;
      setIncomingServerDraft(null);
    } else {
      lastServerDraftRef.current = incoming;
      setIncomingServerDraft(null);
    }
  }, [todo.replyDraft]);

  const flushDraft = async (): Promise<DraftSaveOutcome> => {
    if (!dirtyRef.current || deletedRef.current) return 'ok';
    const id = todoIdRef.current;
    if (!useApp.getState().todos.some((t) => t.id === id)) {
      dirtyRef.current = false;
      return 'skipped';
    }
    const value = draftRef.current;
    if (!inFlightFlushRef.current && value === lastServerDraftRef.current) {
      dirtyRef.current = false;
      return 'ok';
    }
    if (inFlightFlushRef.current && inFlightFlushRef.current.value === value) {
      return inFlightFlushRef.current.promise;
    }
    const promise = (async (): Promise<DraftSaveOutcome> => {
      const outcome = await saveDraftOutcome(id, value);
      if (outcome !== 'ok') return outcome;
      lastServerDraftRef.current = value;
      if (draftRef.current === value) dirtyRef.current = false;
      return 'ok';
    })();
    inFlightFlushRef.current = { value, promise };
    try {
      return await promise;
    } finally {
      if (inFlightFlushRef.current?.promise === promise) {
        inFlightFlushRef.current = null;
      }
    }
  };

  const flushRef = useRef(flushDraft);
  flushRef.current = flushDraft;
  useEffect(() => {
    unmountedRef.current = false;
    const unregister = registerActiveDraftFlusher(todoIdRef.current, () => flushRef.current());
    return () => {
      // 切换/关闭详情面板时兜底保存尚未失焦的草稿（若任务已删除则跳过）
      unregister();
      unmountedRef.current = true;
      skipBlurCleanupRef.current?.();
      skipBlurCleanupRef.current = null;
      void flushRef.current();
    };
  }, []);

  const armSkipNextBlur = useCallback(() => {
    skipBlurCleanupRef.current?.();
    skipNextBlurRef.current = true;
    let timerId: number | null = null;
    const cleanup = () => {
      window.removeEventListener('mouseup', scheduleReset, true);
      window.removeEventListener('blur', scheduleReset);
      if (timerId !== null) {
        window.clearTimeout(timerId);
        timerId = null;
      }
    };
    const scheduleReset = () => {
      window.removeEventListener('mouseup', scheduleReset, true);
      window.removeEventListener('blur', scheduleReset);
      if (timerId !== null) window.clearTimeout(timerId);
      timerId = window.setTimeout(() => {
        timerId = null;
        skipNextBlurRef.current = false;
        if (skipBlurCleanupRef.current === cleanup) {
          skipBlurCleanupRef.current = null;
        }
      }, 0);
    };
    window.addEventListener('mouseup', scheduleReset, true);
    window.addEventListener('blur', scheduleReset);
    skipBlurCleanupRef.current = cleanup;
  }, []);

  const runAction = async (fn: () => Promise<unknown>) => {
    if (busyRef.current || exportingRef.current || useApp.getState().exportingTasks) return;
    busyRef.current = true;
    setBusy(true);
    try {
      await fn();
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const closeMoreMenu = useCallback((opts?: { restoreFocus?: boolean; flushIfDirty?: boolean }) => {
    setMoreMenuOpen(false);
    if (opts?.restoreFocus) {
      moreBtnRef.current?.focus();
    }
    if (opts?.flushIfDirty && dirtyRef.current && !deletedRef.current) {
      void flushRef.current();
    }
  }, []);

  const handleCopyReply = async () => {
    if (!draft.trim()) return;
    await flushDraft();
    await copyText(draftRef.current, todo.id, '建议回复');
  };

  const handleComplete = () =>
    void runAction(async () => {
      const value = draftRef.current;
      const ok = await completeTodo(todo.id, value);
      if (ok) {
        lastServerDraftRef.current = value;
        dirtyRef.current = false;
        setIncomingServerDraft(null);
      }
    });

  const clearDirtyDraft = useCallback(() => {
    dirtyRef.current = false;
    setIncomingServerDraft(null);
  }, []);

  const handleVoid = () => {
    if (busyRef.current || exportingRef.current || useApp.getState().exportingTasks) return;
    setMoreMenuOpen(false);
    void runAction(async () => {
      const ok = await voidTodo(todo.id);
      if (ok) clearDirtyDraft();
    });
  };

  const handleDelete = () => {
    if (busyRef.current || exportingRef.current || useApp.getState().exportingTasks || confirmingDeleteRef.current)
      return;
    confirmingDeleteRef.current = true;
    setMoreMenuOpen(false);
    const todoId = todo.id;
    void (async () => {
      try {
        const confirmed = await confirmDialog({
          title: '删除任务',
          message: '确定要永久删除这条任务记录吗？此操作不可恢复。',
          confirmLabel: '删除',
          tone: 'danger',
        });
        if (unmountedRef.current || busyRef.current || exportingRef.current || useApp.getState().exportingTasks) return;
        if (!confirmed) {
          if (dirtyRef.current && !deletedRef.current) void flushRef.current();
          return;
        }
        await runAction(async () => {
          const ok = await deleteTodo(todoId);
          if (ok) {
            deletedRef.current = true;
            dirtyRef.current = false;
          }
        });
      } finally {
        confirmingDeleteRef.current = false;
      }
    })();
  };

  const handleStop = () =>
    void runAction(async () => {
      const ok = await stopTodo(todo.id);
      if (ok) clearDirtyDraft();
    });

  const handleRecheck = () =>
    void runAction(async () => {
      const ok = await recheckTodo(todo.id);
      if (ok) {
        clearDirtyDraft();
        lastServerDraftRef.current = '';
        draftRef.current = '';
        setDraft('');
      }
    });

  const intentMeta = INTENT_META[todo.intent] ?? INTENT_META.general;
  const active = isActiveStatus(todo.status);
  const running = isRunningStatus(todo.status);
  const usage = normalizeUsage(todo.usage);

  const timelineMessages = useMemo(() => {
    const base =
      todo.messages.length > 0
        ? todo.messages
        : [
            {
              id: todo.id,
              taskId: todo.id,
              msgKey: todo.msgKey,
              senderId: todo.senderId,
              senderName: todo.senderName,
              isMine: false,
              content: todo.content,
              images: todo.images ?? [],
              msgTime: todo.msgTime,
              autoMerged: false,
            },
          ];
    // 兜底：若 todo.images 里存在尚未出现在任何 task_message 中的图片路径，挂到对应触发消息上
    const inMessages = new Set(base.flatMap((m) => (m.images ?? []).map((p) => p.trim())).filter(Boolean));
    const orphanTodoImages = (todo.images ?? []).map((p) => p.trim()).filter((p) => p && !inMessages.has(p));
    const triggerIdx =
      orphanTodoImages.length > 0
        ? Math.max(
            0,
            base.findIndex((m) => m.msgKey === todo.msgKey || !m.isMine),
          )
        : -1;
    return base.map((m, idx) => {
      const merged = idx === triggerIdx ? [...(m.images ?? []), ...orphanTodoImages] : (m.images ?? []);
      const uniqueImages = Array.from(new Set(merged.map((p) => p.trim()).filter(Boolean)));
      return { ...m, images: uniqueImages };
    });
  }, [todo]);

  const lightboxItems = useMemo<TimelineImageItem[]>(() => {
    const seen = new Set<string>();
    const items: TimelineImageItem[] = [];
    for (const m of timelineMessages) {
      const senderLabel = m.isMine ? '我（钉钉）' : m.senderName;
      for (const path of m.images) {
        if (!seen.has(path)) {
          seen.add(path);
          items.push({
            path,
            senderLabel,
            msgTime: m.msgTime,
          });
        }
      }
    }
    return items;
  }, [timelineMessages]);

  const imageCount = lightboxItems.length;
  const openLightboxByPath = useCallback(
    (path: string) => {
      const idx = lightboxItems.findIndex((item) => item.path === path);
      if (idx >= 0) setLightboxIdx(idx);
    },
    [lightboxItems],
  );
  const markPathLoaded = useCallback((path: string) => {
    setLoadedPaths((prev) => (prev[path] ? prev : { ...prev, [path]: true }));
  }, []);

  useEffect(() => {
    setTraceOpen(false);
    setRecentContextOpen(false);
    setMoreMenuOpen(false);
    setLightboxIdx(null);
    setLoadedPaths({});
  }, [todo.id]);

  useEffect(() => {
    if (lightboxIdx !== null && lightboxIdx >= lightboxItems.length) {
      setLightboxIdx(lightboxItems.length > 0 ? lightboxItems.length - 1 : null);
    }
  }, [lightboxIdx, lightboxItems.length]);

  useLayoutEffect(() => {
    if (!moreMenuOpen) return;
    const syncPos = () => {
      const rect = moreBtnRef.current?.getBoundingClientRect();
      if (!rect) return;
      const top = Math.max(8, rect.bottom + 6);
      setMoreMenuPos({
        top,
        right: Math.max(8, window.innerWidth - rect.right),
        maxHeight: Math.max(120, window.innerHeight - top - 8),
      });
    };
    syncPos();
    window.addEventListener('resize', syncPos);
    return () => window.removeEventListener('resize', syncPos);
  }, [moreMenuOpen]);

  useEffect(() => {
    if (!moreMenuOpen) return;
    moreMenuRef.current?.focus({ preventScroll: true });
    const isInsideMenu = (node: Node | null) =>
      Boolean(node && (moreWrapRef.current?.contains(node) || moreMenuRef.current?.contains(node)));
    const shouldSkipFlush = (node: Node | null) =>
      node === replyTextareaRef.current ||
      Boolean(
        node instanceof Element && node.closest('[data-skip-draft-blur="true"]') && !node.closest('button:disabled'),
      );
    const onPointerDown = (e: MouseEvent) => {
      if (exportingRef.current) return;
      const target = e.target as Node | null;
      if (!isInsideMenu(target)) {
        closeMoreMenu({ flushIfDirty: !shouldSkipFlush(target) });
      }
    };
    const onFocusIn = (e: FocusEvent) => {
      if (exportingRef.current) return;
      const target = e.target as Node | null;
      if (!isInsideMenu(target)) {
        closeMoreMenu({ flushIfDirty: !shouldSkipFlush(target) });
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !exportingRef.current) {
        e.stopPropagation();
        closeMoreMenu({ restoreFocus: true, flushIfDirty: true });
      }
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('keydown', onKey, true);
    };
  }, [moreMenuOpen, closeMoreMenu]);

  const handleExportTodo = async (mode: 'save' | 'copy') => {
    if (busyRef.current || exportingRef.current || useApp.getState().exportingTasks) return;
    exportingRef.current = mode;
    setExportingMode(mode);
    try {
      await flushDraft();
      const res = await rpc<AuditExportResult>('audit.exportTodo', {
        todoId: todo.id,
        redact: exportRedact,
        redactProjects: exportRedact && exportRedactProjects,
        mode,
      });
      if (res.cancelled) return;
      setMoreMenuOpen(false);
      if (mode === 'copy') {
        toast(`已复制任务复盘 Markdown（${res.messageCount} 条消息）`, 'success');
      } else {
        if (!isTauriRuntime() && res.markdown) {
          const blob = new Blob([res.markdown], { type: 'text/markdown;charset=utf-8' });
          const url = URL.createObjectURL(blob);
          const a = document.createElement('a');
          a.href = url;
          a.download = res.suggestedFilename || 'dingtalkmate-task.md';
          document.body.appendChild(a);
          a.click();
          a.remove();
          URL.revokeObjectURL(url);
        }
        toast(
          `已导出任务复盘（${res.messageCount} 条上下文消息）`,
          'success',
          res.savedDir
            ? {
                title: '复盘文件已保存',
                action: {
                  label: '打开目录',
                  run: () => {
                    void rpc('app.openPath', { path: res.savedDir }).catch((e) => toast(String(e), 'error'));
                  },
                },
              }
            : { title: '复盘文件已保存' },
        );
      }
    } catch (e) {
      toast(`导出任务复盘失败：${String(e)}`, 'error');
    } finally {
      exportingRef.current = null;
      setExportingMode(null);
    }
  };

  const sourceText = sourceLabel(todo);
  const hasSecondaryMeta =
    imageCount > 0 ||
    Boolean(usage) ||
    Boolean(todo.durationMs) ||
    (todo.status === 'done' && Boolean(todo.completedAt));
  const neverAnalyzed = !todo.reportMd && !todo.replyDraft && (todo.status === 'captured' || todo.status === 'stopped');
  const canAccessProjects = todoHasLinkedProject(todo, projects) || canFallbackProjects(settings, projects);
  const actionDisabled = busy || Boolean(exportingMode) || exportingTasks;

  return (
    <section
      className="detail-pane"
      onMouseDownCapture={(e) => {
        if (e.button !== 0) return;
        if (document.activeElement !== replyTextareaRef.current) return;
        const target = e.target as HTMLElement | null;
        if (!target) return;
        const skipEl = target.closest?.('[data-skip-draft-blur="true"]');
        if (skipEl && !target.closest?.('button:disabled')) {
          armSkipNextBlur();
        }
      }}
    >
      {/* Chatwoot-style Single-Row Sticky Topbar */}
      <header className="detail-topbar">
        <div className="detail-topbar-left">
          {sourceText && (
            <>
              <span className="detail-source" title={sourceText}>
                {sourceText}
              </span>
              <span className="detail-topbar-dot" aria-hidden="true">
                ·
              </span>
            </>
          )}
          <span className="detail-trigger">{triggerLabel(todo.trigger)}</span>
          <StatusPill status={todo.status} />
        </div>

        <div className="detail-topbar-right">
          {running && (
            <button
              type="button"
              className="btn sm danger"
              data-skip-draft-blur="true"
              disabled={actionDisabled}
              onClick={handleStop}
              title="立即停止正在进行的分析，之后可更换项目并重新分析"
            >
              <Square size={11} fill="currentColor" />
              停止分析
            </button>
          )}
          {active && (
            <button
              type="button"
              className="btn sm soft"
              data-skip-draft-blur="true"
              disabled={actionDisabled}
              onClick={handleComplete}
              title={running ? '标记完成并立即停止当前 AI 分析' : '标记任务已完成'}
            >
              <CheckCircle2 size={13} />
              任务完成
            </button>
          )}
          {!running && (
            <span
              style={{ display: 'inline-flex', cursor: !analyzeEnabled ? 'not-allowed' : undefined }}
              title={!analyzeEnabled ? ANALYZE_DISABLED_TIP : undefined}
            >
              <button
                type="button"
                className="btn sm"
                data-skip-draft-blur="true"
                disabled={actionDisabled || !analyzeEnabled}
                style={!analyzeEnabled ? { pointerEvents: 'none' } : undefined}
                onClick={handleRecheck}
                title={
                  analyzeEnabled
                    ? neverAnalyzed
                      ? '调用任务分析模型，基于关联项目或对话上下文生成分析与建议回复'
                      : '基于当前关联项目与最新讨论时间线重新分析并生成回复'
                    : undefined
                }
              >
                <RotateCcw size={13} />
                {neverAnalyzed ? '开始分析' : '重新分析'}
              </button>
            </span>
          )}

          <div className="detail-more-wrap" ref={moreWrapRef}>
            <button
              ref={moreBtnRef}
              type="button"
              className={`detail-icon-btn${moreMenuOpen ? ' active' : ''}`}
              data-skip-draft-blur="true"
              aria-haspopup="dialog"
              aria-expanded={moreMenuOpen}
              aria-controls={moreMenuOpen ? moreMenuId : undefined}
              aria-busy={Boolean(exportingMode)}
              aria-label="更多操作"
              title="更多操作"
              onClick={() => {
                if (exportingRef.current) return;
                if (moreMenuOpen) {
                  closeMoreMenu({ flushIfDirty: true });
                } else {
                  setMoreMenuOpen(true);
                }
              }}
            >
              <MoreHorizontal size={15} />
            </button>
            {moreMenuOpen &&
              createPortal(
                <div
                  ref={moreMenuRef}
                  id={moreMenuId}
                  tabIndex={-1}
                  className={`detail-more-menu${auditEnabled ? ' has-export' : ''}`}
                  role="dialog"
                  aria-label="更多任务操作"
                  style={{ top: moreMenuPos.top, right: moreMenuPos.right, maxHeight: moreMenuPos.maxHeight }}
                >
                  {auditEnabled && (
                    <>
                      <div className="detail-menu-export">
                        <div
                          className="detail-menu-section-title"
                          title="导出本任务的前后聊天记录、AI 分析快照与你的后续回复 (.md)"
                        >
                          <FileDown size={13} />
                          <span>导出复盘 (.md)</span>
                        </div>
                        <label className="audit-opt-check">
                          <input
                            type="checkbox"
                            checked={exportRedact}
                            disabled={Boolean(exportingMode)}
                            onChange={(e) => setExportRedact(e.target.checked)}
                          />
                          <ShieldCheck size={13} style={{ color: 'var(--accent)' }} />
                          <span>脱敏导出（人名/群名/路径/凭据）</span>
                        </label>
                        {exportRedact && (
                          <label className="audit-opt-check detail-menu-subcheck">
                            <input
                              type="checkbox"
                              checked={exportRedactProjects}
                              disabled={Boolean(exportingMode)}
                              onChange={(e) => setExportRedactProjects(e.target.checked)}
                            />
                            <span>同时脱敏项目名</span>
                          </label>
                        )}
                        <div className="detail-menu-export-actions">
                          <button
                            type="button"
                            className="btn sm"
                            disabled={actionDisabled}
                            onClick={() => void handleExportTodo('copy')}
                          >
                            <Copy size={12} />
                            {exportingMode === 'copy' ? '复制中...' : '复制 .md'}
                          </button>
                          <button
                            type="button"
                            className="btn primary sm"
                            disabled={actionDisabled}
                            onClick={() => void handleExportTodo('save')}
                          >
                            <FileDown size={12} />
                            {exportingMode === 'save' ? '保存中...' : '保存 .md'}
                          </button>
                        </div>
                      </div>
                      <div className="detail-menu-sep" />
                    </>
                  )}
                  {active && (
                    <button
                      type="button"
                      className="detail-menu-item"
                      data-skip-draft-blur="true"
                      disabled={actionDisabled}
                      onClick={handleVoid}
                      title={running ? '作废并立即停止当前 AI 分析' : '标记为作废（非有效需求或已无需处理）'}
                    >
                      <Ban size={14} />
                      <span>作废任务</span>
                    </button>
                  )}
                  <button
                    type="button"
                    className="detail-menu-item danger"
                    data-skip-draft-blur="true"
                    disabled={actionDisabled}
                    onClick={handleDelete}
                    title="永久删除该记录"
                  >
                    <Trash2 size={14} />
                    <span>永久删除</span>
                  </button>
                </div>,
                document.body,
              )}
          </div>
        </div>
      </header>

      {/* Scrollable Body */}
      <ScrollArea layout="fill" viewportClassName="detail-scroll">
        {/* Full-width Title & Aligned Property Strip */}
        <div className="detail-doc-head">
          <h2 className="detail-title">{todo.title || todo.content}</h2>
          <div className="detail-prop-row">
            <div className="detail-prop-group">
              <span className={`badge ${intentMeta.cls}`}>{intentMeta.label}</span>
              {todo.routingMode === 'fallback' && <span className="proj-pill fallback">全量项目兜底命中</span>}
              {todo.routingMode === 'revoked' && <span className="proj-pill fallback">原关联项目已删除</span>}
            </div>
            <div className="detail-prop-group">
              <ProjectPicker
                todo={todo}
                disabled={actionDisabled}
                onProjectsReassigned={() => {
                  if (active && todo.status !== 'captured') {
                    clearDirtyDraft();
                    lastServerDraftRef.current = '';
                    draftRef.current = '';
                    setDraft('');
                  }
                }}
              />
            </div>
            {hasSecondaryMeta && (
              <div className="detail-prop-group">
                {imageCount > 0 && (
                  <button
                    type="button"
                    className="proj-pill clickable"
                    title="点击查看附图大图预览（消息附带的截图会随请求发送给多模态模型）"
                    onClick={() => setLightboxIdx(0)}
                  >
                    <ImageIcon size={11} />含 {imageCount} 张图片
                  </button>
                )}
                {usage && (
                  <TokenUsagePill
                    usage={usage}
                    toolCalls={todo.toolTrace.length}
                    model={todo.usageModel || undefined}
                    live={todo.status === 'detecting'}
                  />
                )}
                {todo.durationMs ? (
                  <span className="detail-meta-text">耗时 {formatDuration(todo.durationMs)}</span>
                ) : null}
                {todo.status === 'done' && todo.completedAt ? (
                  <span className="detail-meta-text" title={formatDateTime(todo.completedAt)}>
                    完成于 {formatRelativeTime(todo.completedAt, nowMs)}
                  </span>
                ) : null}
              </div>
            )}
          </div>
        </div>

        {todo.error && (
          <div className="error-box">
            <strong>分析失败：</strong>
            {todo.error}
          </div>
        )}

        {/* Hero Ready-to-Copy Answer Card */}
        <div className="hero-card">
          <div className="hero-card-head">
            <div className="hero-card-title">
              <ClipboardCheck size={15} />
              AI 建议回复
            </div>
            <button
              type="button"
              className="btn sm primary"
              data-skip-draft-blur="true"
              disabled={!draft.trim()}
              onClick={() => void handleCopyReply()}
            >
              <Copy size={13} />
              复制答案
            </button>
          </div>

          {incomingServerDraft !== null && (
            <div className="hero-draft-banner">
              <span>后台已生成新版回复</span>
              <div className="hero-draft-banner-actions">
                <button
                  type="button"
                  className="btn sm soft"
                  data-skip-draft-blur="true"
                  onClick={() => {
                    lastServerDraftRef.current = incomingServerDraft;
                    draftRef.current = incomingServerDraft;
                    dirtyRef.current = false;
                    setDraft(incomingServerDraft);
                    setIncomingServerDraft(null);
                    setAutoFitTick((n) => n + 1);
                  }}
                >
                  采用新版
                </button>
                <button
                  type="button"
                  className="btn sm ghost"
                  data-skip-draft-blur="true"
                  onClick={() => {
                    lastServerDraftRef.current = incomingServerDraft;
                    setIncomingServerDraft(null);
                    dirtyRef.current = true;
                    void flushDraft();
                  }}
                >
                  保留当前
                </button>
              </div>
            </div>
          )}

          <textarea
            ref={replyTextareaRef}
            className="reply-textarea"
            value={draft}
            onFocus={() => {
              skipBlurCleanupRef.current?.();
              skipBlurCleanupRef.current = null;
              skipNextBlurRef.current = false;
            }}
            onChange={(e) => {
              dirtyRef.current = true;
              draftRef.current = e.target.value;
              setDraft(e.target.value);
              fitReplyHeight();
            }}
            onBlur={(e) => {
              // 点击任务状态流转/复制/删除/冲突处理按钮时跳过失焦草稿写盘（含 macOS WKWebView 兜底），避免竞态
              if (skipNextBlurRef.current) {
                skipBlurCleanupRef.current?.();
                skipBlurCleanupRef.current = null;
                skipNextBlurRef.current = false;
                return;
              }
              const nextTarget = e.relatedTarget as HTMLElement | null;
              if (nextTarget?.closest?.('[data-skip-draft-blur="true"]')) return;
              void flushDraft();
            }}
            placeholder={getReplyPlaceholder({
              running,
              status: todo.status,
              neverAnalyzed,
              analyzeEnabled,
            })}
          />

          {todo.copiedAt && (
            <div className="hero-card-foot">
              <span title={formatDateTime(todo.copiedAt)}>上次复制于 {formatRelativeTime(todo.copiedAt, nowMs)}</span>
            </div>
          )}
        </div>

        {/* Dedicated SQL Card when present */}
        {todo.sqlSnippet && todo.sqlSnippet.trim() && (
          <div className="sql-card">
            <div className="sql-card-head">
              <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6 }}>
                <Code2 size={14} style={{ color: 'var(--accent)' }} />
                提取 / 生成的 SQL
              </span>
              <button
                type="button"
                className="btn sm primary"
                onClick={() => void copyText(todo.sqlSnippet ?? '', todo.id, 'SQL 语句')}
              >
                <Copy size={12} />
                复制 SQL
              </button>
            </div>
            <pre className="mono">{todo.sqlSnippet}</pre>
          </div>
        )}

        {/* Evidence vs Discussion Timeline */}
        <div className="panel-card">
          <div className="panel-head">
            <Segmented
              value={subTab}
              onChange={setSubTab}
              options={[
                { value: 'evidence', label: '任务分析' },
                {
                  value: 'timeline',
                  label: '钉钉讨论时间线',
                  count: Math.max(1, todo.messages.length),
                },
              ]}
            />
          </div>

          {subTab === 'evidence' ? (
            <>
              {todo.routingReason && (
                <div className="routing-banner">
                  <Compass size={15} style={{ color: 'var(--accent)', flexShrink: 0, marginTop: 2 }} />
                  <div>
                    <strong>任务识别判断：</strong>
                    {todo.routingReason}
                  </div>
                </div>
              )}

              {todo.recentContext && (
                <div className={`trace-collapse context-collapse${recentContextOpen ? ' open' : ''}`}>
                  <button
                    type="button"
                    className="trace-toggle"
                    aria-expanded={recentContextOpen}
                    aria-controls={`recent-ctx-${todo.id}`}
                    onClick={() => setRecentContextOpen((v) => !v)}
                  >
                    <ChevronDown size={14} className="trace-chevron" aria-hidden="true" />
                    <MessageSquare size={13} />
                    <span className="trace-title">触发前原始会话上下文</span>
                    <span className="trace-hint">{recentContextOpen ? '收起' : '展开查看'}</span>
                  </button>
                  {recentContextOpen && (
                    <ScrollArea
                      visibility="subtle"
                      viewportClassName="context-collapse-body"
                      viewportProps={{ id: `recent-ctx-${todo.id}` }}
                    >
                      {todo.recentContext}
                    </ScrollArea>
                  )}
                </div>
              )}

              {todo.contextSummary && (
                <div className="routing-banner">
                  <MessageSquare size={15} style={{ color: 'var(--accent)', flexShrink: 0, marginTop: 2 }} />
                  <div>
                    <strong>前文背景备注：</strong>
                    {todo.contextSummary}
                  </div>
                </div>
              )}

              {todo.reportMd ? (
                <MarkdownText text={todo.reportMd} />
              ) : (
                <p style={{ margin: 0, color: 'var(--text-3)', fontSize: 12.5 }}>
                  {getEmptyReportHint({
                    running,
                    status: todo.status,
                    neverAnalyzed,
                    analyzeEnabled,
                    canAccessProjects,
                  })}
                </p>
              )}

              {todo.toolTrace.length > 0 && (
                <div className={`trace-collapse${traceOpen ? ' open' : ''}`}>
                  <button
                    type="button"
                    className="trace-toggle"
                    aria-expanded={traceOpen}
                    aria-controls={`trace-list-${todo.id}`}
                    onClick={() => setTraceOpen((v) => !v)}
                  >
                    <ChevronDown size={14} className="trace-chevron" aria-hidden="true" />
                    <Terminal size={13} />
                    <span className="trace-title">只读工具调用轨迹</span>
                    <span className="trace-count">{todo.toolTrace.length} 步</span>
                    <span className="trace-hint">{traceOpen ? '收起' : '展开查看'}</span>
                  </button>
                  {traceOpen && (
                    <ScrollArea
                      visibility="subtle"
                      viewportClassName="trace-list"
                      viewportProps={{ id: `trace-list-${todo.id}` }}
                    >
                      {todo.toolTrace.map((t, idx) => (
                        <div key={idx} className="trace-item">
                          <span className="trace-tool mono">{t.tool}</span>
                          <span className="trace-proj" title={t.project}>
                            {t.project}
                          </span>
                          <span className="trace-args mono">
                            {t.args} → {t.resultSummary}
                          </span>
                        </div>
                      ))}
                    </ScrollArea>
                  )}
                </div>
              )}
            </>
          ) : (
            <div className="timeline">
              {timelineMessages.map((m) => {
                const hasImages = m.images.length > 0;
                const anyImageLoaded = hasImages && m.images.some((p) => loadedPaths[p]);
                const hideImagePlaceholder = anyImageLoaded && m.content.trim() === '[图片]';
                return (
                  <div key={m.id} className={`timeline-msg${m.isMine ? ' mine' : ''}`}>
                    <div className="timeline-msg-head">
                      <span className="timeline-sender">
                        <MessageSquare size={12} />
                        {m.isMine ? '我（钉钉）' : m.senderName}
                        {m.autoMerged && (
                          <span className="proj-pill">
                            <GitMerge size={10} />
                            AI 自动归并
                          </span>
                        )}
                      </span>
                      <span style={{ color: 'var(--text-3)' }}>{formatTime(m.msgTime)}</span>
                    </div>
                    <div className="timeline-body">
                      {!hideImagePlaceholder && m.content}
                      {hasImages && (
                        <TimelineImageGallery
                          todoId={todo.id}
                          images={m.images}
                          onOpen={openLightboxByPath}
                          onImageLoaded={markPathLoaded}
                        />
                      )}
                    </div>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </ScrollArea>

      <ImageLightbox
        todoId={todo.id}
        items={lightboxItems}
        index={lightboxIdx}
        onChangeIndex={setLightboxIdx}
        onClose={() => setLightboxIdx(null)}
      />
    </section>
  );
}
