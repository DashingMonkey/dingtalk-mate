import { useCallback, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  AlertCircle,
  ArrowRight,
  Ban,
  Calendar,
  Check,
  CheckCircle2,
  ChevronDown,
  Copy,
  Database,
  FileDown,
  FolderGit2,
  Inbox as InboxIcon,
  Link2,
  MessageSquare,
  RefreshCw,
  RotateCcw,
  Search,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import { isTauriRuntime, rpc } from '../bridge';
import {
  type DateFilter,
  INTENT_META,
  downloadMarkdownFile,
  formatDateTime,
  formatDayGroupLabel,
  formatLocalYMD,
  formatRelativeTime,
  formatTaskExportMarkdown,
  isActiveStatus,
  matchDateFilter,
  parseLocalYMDStart,
  sourceLabel,
  taskFilterTime,
  taskMessageTime,
} from '../lib';
import { type DeskTab, flushPendingDrafts, useApp } from '../state';
import { formatTokenCompact, formatUsageSummaryTitle, normalizeUsage } from '../usage';
import type { TaskExportSaveResult, Todo } from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { StatusPill } from './StatusPill';
import { TodoDetail } from './TodoDetail';

const DATE_FILTER_OPTIONS: { value: Exclude<DateFilter, 'custom'>; label: string }[] = [
  { value: 'all', label: '全部' },
  { value: 'today', label: '今天' },
  { value: 'yesterday', label: '昨天' },
  { value: '7d', label: '近 7 天' },
];

const DESK_TAB_LABELS: Record<DeskTab, string> = {
  active: '进行中',
  done: '已完成',
  voided: '已作废',
  ignored: '已过滤',
};

function matchTab(todo: Todo, tab: DeskTab): boolean {
  if (tab === 'active') return isActiveStatus(todo.status);
  return todo.status === tab;
}

/** 右键菜单视口内定位（参考 Collate positionContextMenu），靠边自动翻折。 */
function positionContextMenu(
  x: number,
  y: number,
  width: number,
  height: number,
): { left: number; top: number; origin: string } {
  const viewportWidth = window.innerWidth;
  const viewportHeight = window.innerHeight;
  const flippedX = x + width > viewportWidth - 8 && x - width >= 8;
  const left = flippedX ? x - width : Math.max(8, Math.min(x, viewportWidth - width - 8));
  const flippedY = y + height > viewportHeight - 12 && y - height >= 44;
  const top = flippedY ? y - height : Math.max(44, Math.min(y, viewportHeight - height - 12));
  return {
    left,
    top,
    origin: `${flippedY ? 'bottom' : 'top'} ${flippedX ? 'right' : 'left'}`,
  };
}

function buildDateHeading(filter: DateFilter, customStart: string, customEnd: string, refMs: number): string {
  if (filter === 'today') return `今天 (${formatLocalYMD(refMs)})`;
  if (filter === 'yesterday') {
    const y = new Date(refMs);
    y.setDate(y.getDate() - 1);
    return `昨天 (${formatLocalYMD(y.getTime())})`;
  }
  if (filter === '7d') return '近 7 天';
  if (filter === 'custom') {
    const s = parseLocalYMDStart(customStart);
    const e = parseLocalYMDStart(customEnd);
    if (s !== null && e !== null) {
      const [lo, hi] = s <= e ? [customStart, customEnd] : [customEnd, customStart];
      return lo === hi ? lo : `${lo} ~ ${hi}`;
    }
    if (s !== null) return `${customStart} 起`;
    if (e !== null) return `截至 ${customEnd}`;
    return '自定义日期';
  }
  return '全部日期';
}

interface ContextMenuState {
  x: number;
  y: number;
  todoId: string;
}

export function Inbox() {
  const todos = useApp((s) => s.todos);
  const projects = useApp((s) => s.projects);
  const bindings = useApp((s) => s.bindings);
  const settings = useApp((s) => s.settings);
  const source = useApp((s) => s.source);
  const modelConfig = useApp((s) => s.modelConfig);
  const setPage = useApp((s) => s.setPage);
  const openSettings = useApp((s) => s.openSettings);
  const deskTab = useApp((s) => s.deskTab);
  const setDeskTab = useApp((s) => s.setDeskTab);
  const dateFilter = useApp((s) => s.dateFilter);
  const setDateFilter = useApp((s) => s.setDateFilter);
  const customDateStart = useApp((s) => s.customDateStart);
  const customDateEnd = useApp((s) => s.customDateEnd);
  const setCustomDateRange = useApp((s) => s.setCustomDateRange);
  const searchQuery = useApp((s) => s.searchQuery);
  const setSearchQuery = useApp((s) => s.setSearchQuery);
  const selectedId = useApp((s) => s.selectedId);
  const selectTodo = useApp((s) => s.selectTodo);
  const completeTodos = useApp((s) => s.completeTodos);
  const voidTodos = useApp((s) => s.voidTodos);
  const deleteTodos = useApp((s) => s.deleteTodos);
  const restoreTodos = useApp((s) => s.restoreTodos);
  const exporting = useApp((s) => s.exportingTasks);
  const setExportingTasks = useApp((s) => s.setExportingTasks);
  const toast = useApp((s) => s.toast);

  const [multiSelected, setMultiSelected] = useState<Set<string>>(() => new Set());
  const [anchorId, setAnchorId] = useState<string | null>(null);
  const [ctxMenu, setCtxMenu] = useState<ContextMenuState | null>(null);
  const [acting, setActing] = useState(false);
  const [exportMenuOpen, setExportMenuOpen] = useState(false);
  const [exportMenuPos, setExportMenuPos] = useState<{ top: number; left: number }>({ top: 96, left: 160 });
  const actingRef = useRef(false);
  const confirmingDeleteRef = useRef(false);
  const exportMenuId = useId();
  const exportWrapRef = useRef<HTMLDivElement | null>(null);
  const exportBtnRef = useRef<HTMLButtonElement | null>(null);
  const exportMenuRef = useRef<HTMLDivElement | null>(null);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const listRootRef = useRef<HTMLDivElement>(null);

  // 定时及切回前台时刷新相对时间与自然日边界，避免跨午夜或休眠唤醒后日期筛选滞后
  useEffect(() => {
    const syncNow = () => setNowMs(Date.now());
    const onVisibility = () => {
      if (!document.hidden) syncNow();
    };
    const timer = window.setInterval(syncNow, 30_000);
    document.addEventListener('visibilitychange', onVisibility);
    window.addEventListener('focus', syncNow);
    return () => {
      window.clearInterval(timer);
      document.removeEventListener('visibilitychange', onVisibility);
      window.removeEventListener('focus', syncNow);
    };
  }, []);

  const counts = {
    active: todos.filter((t) => isActiveStatus(t.status)).length,
    done: todos.filter((t) => t.status === 'done').length,
    voided: todos.filter((t) => t.status === 'voided').length,
    ignored: todos.filter((t) => t.status === 'ignored').length,
  };

  const sortByCompleted = deskTab === 'done';

  const tabTodos = useMemo(
    () =>
      todos
        .filter((t) => matchTab(t, deskTab))
        .sort(
          (a, b) =>
            taskFilterTime(b, sortByCompleted) - taskFilterTime(a, sortByCompleted) || b.createdAt - a.createdAt,
        ),
    [todos, deskTab, sortByCompleted],
  );

  const q = searchQuery.trim().toLowerCase();
  const filtered = useMemo(
    () =>
      tabTodos.filter((t) => {
        const ts = taskFilterTime(t, sortByCompleted);
        if (!matchDateFilter(ts, dateFilter, customDateStart, customDateEnd, nowMs)) return false;
        if (q) {
          const hay = `${t.title} ${t.content} ${t.convTitle} ${t.senderName} ${t.replyDraft ?? ''}`.toLowerCase();
          if (!hay.includes(q)) return false;
        }
        return true;
      }),
    [tabTodos, sortByCompleted, dateFilter, customDateStart, customDateEnd, nowMs, q],
  );

  const dayGroups = useMemo(() => {
    const map = new Map<string, Todo[]>();
    for (const todo of filtered) {
      const ymd = formatLocalYMD(taskFilterTime(todo, sortByCompleted));
      const bucket = map.get(ymd);
      if (bucket) bucket.push(todo);
      else map.set(ymd, [todo]);
    }
    return Array.from(map.entries()).map(([ymd, items]) => ({
      ymd,
      label: formatDayGroupLabel(ymd, nowMs),
      items,
    }));
  }, [filtered, sortByCompleted, nowMs]);

  const selected = filtered.find((t) => t.id === selectedId) ?? filtered[0] ?? null;
  const orderedIds = filtered.map((t) => t.id);
  const selectedIds = orderedIds.filter((id) => multiSelected.has(id));
  const allSelected = filtered.length > 0 && selectedIds.length === filtered.length;
  const exportScopeIds = selectedIds.length > 0 ? selectedIds : orderedIds;

  // 保证 selectedId 始终指向当前展示项，避免排序/状态变化后视图与选中状态脱节
  useEffect(() => {
    if (selected && selected.id !== selectedId) selectTodo(selected.id);
  }, [selected, selectedId, selectTodo]);

  // 切换标签 / 日期筛选 / 搜索时清理多选与弹窗状态
  useEffect(() => {
    setMultiSelected(new Set());
    setAnchorId(null);
    setCtxMenu(null);
    setExportMenuOpen(false);
  }, [deskTab, dateFilter, customDateStart, customDateEnd, searchQuery]);

  // 已选任务全部离开当前列表时清理多选
  useEffect(() => {
    if (multiSelected.size > 0 && selectedIds.length === 0) {
      setMultiSelected(new Set());
      setAnchorId(null);
    }
  }, [multiSelected.size, selectedIds.length]);

  // 后台刷新导致列表清空时自动收起导出菜单
  useEffect(() => {
    if (exportMenuOpen && exportScopeIds.length === 0) {
      setExportMenuOpen(false);
    }
  }, [exportMenuOpen, exportScopeIds.length]);

  // 右键菜单：点击外部 / Esc / 视口变化时关闭
  useEffect(() => {
    if (!ctxMenu) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target as Element | null;
      if (!target?.closest?.('.context-menu')) setCtxMenu(null);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') setCtxMenu(null);
    };
    const close = () => setCtxMenu(null);
    document.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('resize', close);
    window.addEventListener('scroll', close, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('resize', close);
      window.removeEventListener('scroll', close, true);
    };
  }, [ctxMenu]);

  // 导出下拉菜单定位
  useLayoutEffect(() => {
    if (!exportMenuOpen) return;
    const syncPos = () => {
      const rect = exportBtnRef.current?.getBoundingClientRect();
      if (!rect) return;
      const menuWidth = 208;
      const top = Math.max(8, Math.min(rect.bottom + 6, window.innerHeight - 130));
      const left = Math.max(8, Math.min(rect.right - menuWidth, window.innerWidth - menuWidth - 8));
      setExportMenuPos({ top, left });
    };
    syncPos();
    window.addEventListener('resize', syncPos);
    return () => window.removeEventListener('resize', syncPos);
  }, [exportMenuOpen]);

  // 导出下拉菜单：聚焦首个菜单项、点击外部 / 焦点移出 / Esc / 方向键导航
  useEffect(() => {
    if (!exportMenuOpen) return;
    const firstItem = exportMenuRef.current?.querySelector<HTMLButtonElement>('button[role="menuitem"]:not(:disabled)');
    (firstItem ?? exportMenuRef.current)?.focus({ preventScroll: true });

    const isInside = (node: Node | null) =>
      Boolean(node && (exportWrapRef.current?.contains(node) || exportMenuRef.current?.contains(node)));
    const onPointerDown = (event: PointerEvent) => {
      if (useApp.getState().exportingTasks) return;
      if (!isInside(event.target as Node | null)) {
        setExportMenuOpen(false);
      }
    };
    const onFocusIn = (event: FocusEvent) => {
      if (useApp.getState().exportingTasks) return;
      if (!isInside(event.target as Node | null)) {
        setExportMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (useApp.getState().exportingTasks) return;
      if (event.key === 'Escape') {
        event.stopPropagation();
        setExportMenuOpen(false);
        exportBtnRef.current?.focus();
        return;
      }
      if (event.key === 'ArrowDown' || event.key === 'ArrowUp' || event.key === 'Home' || event.key === 'End') {
        const items = Array.from(
          exportMenuRef.current?.querySelectorAll<HTMLButtonElement>('button[role="menuitem"]:not(:disabled)') ?? [],
        );
        if (items.length === 0) return;
        event.preventDefault();
        const curIdx = items.indexOf(document.activeElement as HTMLButtonElement);
        let nextIdx = 0;
        if (event.key === 'ArrowDown') nextIdx = curIdx < 0 ? 0 : (curIdx + 1) % items.length;
        else if (event.key === 'ArrowUp') nextIdx = curIdx <= 0 ? items.length - 1 : curIdx - 1;
        else if (event.key === 'End') nextIdx = items.length - 1;
        items[nextIdx]?.focus();
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    document.addEventListener('focusin', onFocusIn);
    document.addEventListener('keydown', onKeyDown, true);
    return () => {
      document.removeEventListener('pointerdown', onPointerDown);
      document.removeEventListener('focusin', onFocusIn);
      document.removeEventListener('keydown', onKeyDown, true);
    };
  }, [exportMenuOpen]);

  const selectDateFilter = (next: DateFilter) => {
    const currentNow = Date.now();
    setNowMs(currentNow);
    if (next === 'custom' && !customDateStart && !customDateEnd) {
      const today = formatLocalYMD(currentNow);
      const start = new Date(currentNow);
      start.setDate(start.getDate() - 6);
      setCustomDateRange(formatLocalYMD(start.getTime()), today);
    }
    setDateFilter(next);
  };

  const runTaskExport = useCallback(
    async (mode: 'copy' | 'save', targetIds: string[], headingTitle: string, filenameBase?: string) => {
      if (targetIds.length === 0 || actingRef.current || useApp.getState().exportingTasks) return;
      setExportingTasks(true);
      setExportMenuOpen(false);
      setCtxMenu(null);
      try {
        // 先显式刷盘右侧可能处于脏态的回复草稿；若草稿保存失败则中止导出，避免静默导出旧文案
        const draftOk = await flushPendingDrafts(targetIds);
        if (!draftOk) {
          toast('最新编辑的回复草稿保存失败，已取消导出以免导出旧内容', 'error');
          return;
        }

        const todoById = new Map(useApp.getState().todos.map((t) => [t.id, t]));
        const items = targetIds.map((id) => todoById.get(id)).filter((t): t is Todo => Boolean(t));
        if (items.length === 0) {
          toast('没有可导出的任务', 'warning');
          return;
        }

        const markdown = formatTaskExportMarkdown(items, headingTitle);
        if (mode === 'copy') {
          await rpc('app.copy', { text: markdown });
          toast(`已复制 ${items.length} 条任务（含标题与建议回复）`, 'success');
          return;
        }

        const suggestedFilename = `dingtalkmate-${filenameBase || deskTab}-${formatLocalYMD(nowMs)}.md`;
        if (!isTauriRuntime()) {
          downloadMarkdownFile(suggestedFilename, markdown);
          toast(`已导出 ${items.length} 条任务`, 'success', { title: '任务文件已保存' });
          return;
        }

        const res = await rpc<TaskExportSaveResult>('todo.saveMarkdown', {
          markdown,
          suggestedFilename,
        });
        if (res.cancelled) return;
        toast(
          `已导出 ${items.length} 条任务（含标题与建议回复）`,
          'success',
          res.savedDir
            ? {
                title: '任务文件已保存',
                action: {
                  label: '打开目录',
                  run: () => {
                    void rpc('app.openPath', { path: res.savedDir }).catch((e) => toast(String(e), 'error'));
                  },
                },
              }
            : { title: '任务文件已保存' },
        );
      } catch (e) {
        toast(`${mode === 'copy' ? '复制' : '导出'}任务失败：${String(e)}`, 'error');
      } finally {
        setExportingTasks(false);
      }
    },
    [deskTab, nowMs, setExportingTasks, toast],
  );

  const buildCurrentScopeHeading = () => {
    const tabName = DESK_TAB_LABELS[deskTab];
    if (selectedIds.length > 0) return `已选任务 · ${tabName}`;
    return `${tabName}任务 · ${buildDateHeading(dateFilter, customDateStart, customDateEnd, nowMs)}`;
  };

  const clearMultiSelect = () => {
    setMultiSelected(new Set());
    setAnchorId(null);
    setCtxMenu(null);
  };

  const applyMultiSelect = (targetId: string, modifiers: { shift: boolean; toggle: boolean }) => {
    const targetIndex = orderedIds.indexOf(targetId);
    if (targetIndex < 0) return;
    const baseAnchor =
      (anchorId && orderedIds.includes(anchorId) ? anchorId : null) ??
      (selectedId && orderedIds.includes(selectedId) ? selectedId : null);
    if (modifiers.shift) {
      const anchorIndex = baseAnchor ? orderedIds.indexOf(baseAnchor) : -1;
      const range =
        anchorIndex < 0
          ? [targetId]
          : orderedIds.slice(Math.min(anchorIndex, targetIndex), Math.max(anchorIndex, targetIndex) + 1);
      const next = modifiers.toggle ? new Set(multiSelected) : new Set<string>();
      for (const id of range) next.add(id);
      setMultiSelected(next);
      setAnchorId(anchorIndex < 0 ? targetId : baseAnchor);
      return;
    }
    if (modifiers.toggle) {
      const next = new Set(multiSelected);
      if (next.has(targetId)) next.delete(targetId);
      else next.add(targetId);
      setMultiSelected(next);
      setAnchorId(targetId);
      return;
    }
    setMultiSelected(new Set([targetId]));
    setAnchorId(targetId);
  };

  const runBulkAction = async (ids: string[], action: 'complete' | 'void' | 'delete' | 'restore') => {
    if (ids.length === 0 || actingRef.current || useApp.getState().exportingTasks || confirmingDeleteRef.current)
      return;
    if (action === 'delete') {
      const prompt =
        ids.length > 1
          ? `确定要永久删除所选的 ${ids.length} 条任务记录吗？此操作不可恢复。`
          : '确定要永久删除这条任务记录吗？此操作不可恢复。';
      setCtxMenu(null);
      setExportMenuOpen(false);
      confirmingDeleteRef.current = true;
      let confirmed = false;
      try {
        confirmed = await confirmDialog({
          title: ids.length > 1 ? '批量删除任务' : '删除任务',
          message: prompt,
          confirmLabel: '删除',
          tone: 'danger',
        });
      } finally {
        confirmingDeleteRef.current = false;
      }
      if (!confirmed || actingRef.current || useApp.getState().exportingTasks) return;
    }
    actingRef.current = true;
    setActing(true);
    setCtxMenu(null);
    setExportMenuOpen(false);
    try {
      const ok =
        action === 'complete'
          ? await completeTodos(ids)
          : action === 'void'
            ? await voidTodos(ids)
            : action === 'restore'
              ? await restoreTodos(ids)
              : await deleteTodos(ids);
      if (ok) {
        setMultiSelected(new Set());
        setAnchorId(null);
      }
    } finally {
      actingRef.current = false;
      setActing(false);
    }
  };

  const toggleSelectAll = () => {
    if (allSelected) {
      setMultiSelected(new Set());
      setAnchorId(null);
    } else {
      setMultiSelected(new Set(orderedIds));
      setAnchorId(orderedIds[0] ?? null);
    }
  };

  const ctxTargetIds =
    ctxMenu && multiSelected.has(ctxMenu.todoId) && selectedIds.length > 0
      ? selectedIds
      : ctxMenu
        ? [ctxMenu.todoId]
        : [];
  const ctxTargetTodo = ctxMenu ? (todos.find((t) => t.id === ctxMenu.todoId) ?? null) : null;
  const ctxIsRestorable = ctxTargetTodo
    ? ['done', 'voided', 'ignored'].includes(ctxTargetTodo.status)
    : deskTab !== 'active';

  const dateFilterTooltip = sortByCompleted ? '按任务完成时间筛选（跨天完成归入完成当日）' : '按最新消息时间筛选';
  const hasDateFilter = dateFilter !== 'all';
  const hasSearch = Boolean(searchQuery.trim());
  const emptyResetLabel = hasDateFilter && hasSearch ? '重置筛选' : hasSearch ? '清空搜索' : '查看全部日期';

  const engineReady = modelConfig.triageReady;
  const sourceReady = source.configured || source.ok;
  const hasProjects = projects.length > 0;
  const enabledBindingsCount = useMemo(() => bindings.filter((b) => b.enabled).length, [bindings]);
  const hasEnabledBindings = enabledBindingsCount > 0;
  const allRequiredReady = sourceReady && engineReady;
  const sourceListening = source.ok && !source.paused;
  const bulkDisabled = acting || exporting;

  return (
    <div
      className="desk-layout"
      onKeyDown={(event) => {
        const target = event.target as HTMLElement | null;
        if (target?.closest?.('input, textarea, select')) return;
        if (
          document.querySelector(
            '[role="dialog"][aria-modal="true"], [role="alertdialog"][aria-modal="true"], dialog[open]',
          )
        )
          return;
        if (event.key === 'Escape') {
          if (exportMenuOpen) {
            setExportMenuOpen(false);
            return;
          }
          if (ctxMenu) {
            setCtxMenu(null);
            return;
          }
          if (multiSelected.size > 0) clearMultiSelect();
        } else if (
          (event.key === 'Delete' || event.key === 'Backspace') &&
          selectedIds.length > 0 &&
          !exportMenuOpen &&
          !ctxMenu &&
          !exporting
        ) {
          event.preventDefault();
          void runBulkAction(selectedIds, 'delete');
        }
      }}
    >
      {/* Left Queue Pane */}
      <div className="desk-list-pane" ref={listRootRef} tabIndex={-1}>
        <div className="desk-list-header">
          <Segmented<DeskTab>
            value={deskTab}
            onChange={(tab) => setDeskTab(tab)}
            options={[
              { value: 'active', label: '进行中', count: counts.active },
              { value: 'done', label: '已完成', count: counts.done },
              { value: 'voided', label: '已作废', count: counts.voided },
              { value: 'ignored', label: '已过滤', count: counts.ignored },
            ]}
          />

          <div className="desk-search-row">
            <div className="search-box">
              <Search size={14} />
              <input
                className="input"
                value={searchQuery}
                onChange={(e) => setSearchQuery(e.target.value)}
                placeholder="搜索任务、群聊或联系人..."
              />
              {searchQuery && (
                <button
                  type="button"
                  className="search-clear-btn"
                  aria-label="清空搜索"
                  title="清空搜索"
                  onClick={() => setSearchQuery('')}
                >
                  <X size={12} />
                </button>
              )}
            </div>

            <div className="desk-export-wrap" ref={exportWrapRef}>
              <button
                ref={exportBtnRef}
                type="button"
                className={`desk-export-btn${exportMenuOpen ? ' active' : ''}`}
                disabled={exportScopeIds.length === 0 || bulkDisabled}
                aria-haspopup="menu"
                aria-expanded={exportMenuOpen}
                aria-controls={exportMenuOpen ? exportMenuId : undefined}
                aria-busy={exporting}
                title={
                  selectedIds.length > 0
                    ? `导出已选 ${selectedIds.length} 条任务（含标题与 AI 建议回复）`
                    : `导出当前列表 ${filtered.length} 条任务（含标题与 AI 建议回复）`
                }
                onClick={() => {
                  if (actingRef.current || useApp.getState().exportingTasks) return;
                  setCtxMenu(null);
                  setExportMenuOpen((v) => !v);
                }}
              >
                <FileDown size={13} />
                <span>{exporting ? '导出中…' : '导出'}</span>
                {!exporting && <ChevronDown size={11} className="desk-export-chev" aria-hidden="true" />}
              </button>
            </div>
          </div>

          <div className="date-filter-bar" role="group" aria-label="按日期筛选">
            <div className="date-filter-pills">
              {DATE_FILTER_OPTIONS.map((opt) => (
                <button
                  key={opt.value}
                  type="button"
                  className={`date-tab-btn${dateFilter === opt.value ? ' active' : ''}`}
                  aria-pressed={dateFilter === opt.value}
                  title={dateFilterTooltip}
                  onClick={() => selectDateFilter(opt.value)}
                >
                  {opt.label}
                </button>
              ))}
              <button
                type="button"
                className={`date-tab-btn date-custom-btn${dateFilter === 'custom' ? ' active' : ''}`}
                aria-pressed={dateFilter === 'custom'}
                aria-label="自定义日期区间"
                title={`自定义日期区间（${dateFilterTooltip}）`}
                onClick={() => selectDateFilter('custom')}
              >
                <Calendar size={14} strokeWidth={1.75} />
              </button>
            </div>
            <span className="date-filter-total">{filtered.length} 条</span>
          </div>

          {dateFilter === 'custom' && (
            <div className="date-custom-range">
              <input
                type="date"
                className="input date-custom-input"
                aria-label="开始日期"
                value={customDateStart}
                onChange={(e) => setCustomDateRange(e.target.value, customDateEnd)}
              />
              <span className="date-custom-sep">至</span>
              <input
                type="date"
                className="input date-custom-input"
                aria-label="结束日期"
                value={customDateEnd}
                onChange={(e) => setCustomDateRange(customDateStart, e.target.value)}
              />
            </div>
          )}
        </div>

        {selectedIds.length > 0 && (
          <div className="batch-select-bar" role="toolbar" aria-label="批量操作">
            <span className="batch-select-count">已选 {selectedIds.length} 项</span>
            <button type="button" className="tool-chip" onClick={toggleSelectAll}>
              {allSelected ? '全不选' : '全选'}
            </button>
            <button
              type="button"
              className="tool-chip"
              disabled={bulkDisabled}
              title="复制所选任务（含标题与建议回复）"
              onClick={() => void runTaskExport('copy', selectedIds, buildCurrentScopeHeading())}
            >
              复制
            </button>
            <button
              type="button"
              className="tool-chip"
              disabled={bulkDisabled}
              title="保存所选任务为 .md 文件"
              onClick={() => void runTaskExport('save', selectedIds, buildCurrentScopeHeading(), `${deskTab}-selected`)}
            >
              导出
            </button>
            {deskTab !== 'active' && (
              <button
                type="button"
                className="tool-chip"
                disabled={bulkDisabled}
                title="还原所选任务"
                onClick={() => void runBulkAction(selectedIds, 'restore')}
              >
                还原
              </button>
            )}
            <button
              type="button"
              className="tool-chip danger-chip"
              disabled={bulkDisabled}
              title="永久删除所选任务"
              onClick={() => void runBulkAction(selectedIds, 'delete')}
            >
              删除
            </button>
            <button
              type="button"
              className="icon-btn"
              aria-label="取消多选"
              title="取消多选（Esc）"
              onClick={clearMultiSelect}
            >
              <X size={12} />
            </button>
          </div>
        )}

        <ScrollArea layout="fill" visibility="subtle" viewportClassName="desk-list-scroll">
          {filtered.length === 0 ? (
            <div className="empty-state">
              <InboxIcon size={28} />
              <h3>当前队列为空</h3>
              {(hasDateFilter || hasSearch) && (
                <button
                  type="button"
                  className="btn sm"
                  onClick={() => {
                    if (hasDateFilter) setDateFilter('all');
                    if (hasSearch) setSearchQuery('');
                  }}
                >
                  {emptyResetLabel}
                </button>
              )}
            </div>
          ) : (
            dayGroups.map((group) => (
              <div key={group.ymd} className="day-group">
                <div className="day-group-header">
                  <div className="day-group-meta">
                    <span className="day-group-title">{group.label.title}</span>
                    {group.label.sub && <span className="day-group-sub">{group.label.sub}</span>}
                    <span className="day-group-count">{group.items.length}</span>
                  </div>
                  <button
                    type="button"
                    className="day-group-copy-btn"
                    disabled={bulkDisabled}
                    title={`复制 ${group.label.title} 这 ${group.items.length} 条任务的标题与建议回复`}
                    onClick={() => {
                      const dateText =
                        group.label.title === '今天' || group.label.title === '昨天'
                          ? `${group.label.title} (${group.ymd})`
                          : group.ymd;
                      void runTaskExport(
                        'copy',
                        group.items.map((item) => item.id),
                        `${DESK_TAB_LABELS[deskTab]}任务 · ${dateText}`,
                      );
                    }}
                  >
                    <Copy size={11} />
                    <span>复制当日</span>
                  </button>
                </div>

                {group.items.map((todo) => {
                  const intent = INTENT_META[todo.intent] ?? INTENT_META.general;
                  const linkedProjects = todo.projectIds
                    .map((pid) => projects.find((p) => p.id === pid))
                    .filter((p): p is NonNullable<typeof p> => Boolean(p));
                  const isMulti = multiSelected.has(todo.id);
                  const analyzing = todo.status === 'detecting';
                  const msgTs = taskMessageTime(todo);
                  const displayTs = taskFilterTime(todo, sortByCompleted);
                  const timeTitle =
                    todo.status === 'done' && todo.completedAt
                      ? sortByCompleted
                        ? `完成时间：${formatDateTime(todo.completedAt)}\n消息时间：${formatDateTime(msgTs)}`
                        : `消息时间：${formatDateTime(msgTs)}\n完成时间：${formatDateTime(todo.completedAt)}`
                      : `消息时间：${formatDateTime(msgTs)}`;
                  const usage = normalizeUsage(todo.usage);

                  return (
                    <button
                      key={todo.id}
                      type="button"
                      className={`task-card${selected?.id === todo.id ? ' selected' : ''}${
                        isMulti ? ' multi-selected' : ''
                      }${analyzing ? ' is-analyzing' : ''}`}
                      aria-pressed={isMulti}
                      onClick={(event) => {
                        if (event.shiftKey || event.metaKey || event.ctrlKey) {
                          event.preventDefault();
                          applyMultiSelect(todo.id, {
                            shift: event.shiftKey,
                            toggle: event.metaKey || event.ctrlKey,
                          });
                          return;
                        }
                        clearMultiSelect();
                        setAnchorId(todo.id);
                        selectTodo(todo.id);
                      }}
                      onContextMenu={(event) => {
                        event.preventDefault();
                        // 右键未选中的项：不写入幽灵 multiSelected，直接以该单条作为右键目标；右键已选中项则保留多选
                        if (!multiSelected.has(todo.id) && multiSelected.size > 0) {
                          setMultiSelected(new Set());
                          setAnchorId(null);
                        }
                        setExportMenuOpen(false);
                        setCtxMenu({ x: event.clientX, y: event.clientY, todoId: todo.id });
                      }}
                    >
                      {analyzing && (
                        <span className="task-card-glow" aria-hidden="true">
                          <span className="task-card-glow-rotor" />
                          <span className="task-card-glow-inner" />
                        </span>
                      )}

                      <div className="task-card-top">
                        <div className="task-card-badges">
                          <span className={`badge ${intent.cls}`}>{intent.short}</span>
                          <StatusPill status={todo.status} />
                          {todo.routingMode === 'fallback' && <span className="proj-pill fallback">兜底</span>}
                          {todo.routingMode === 'revoked' && linkedProjects.length === 0 && (
                            <span className="proj-pill fallback">原项目已删</span>
                          )}
                          {todo.routingMode === 'unassigned' &&
                            todo.status === 'stopped' &&
                            projects.length > 0 &&
                            linkedProjects.length === 0 && <span className="proj-pill fallback">待选项目</span>}
                        </div>
                        <span className="task-card-time" title={timeTitle}>
                          {formatRelativeTime(displayTs, nowMs)}
                        </span>
                      </div>

                      <div className="task-card-title">{todo.title || todo.content}</div>
                      <div className="task-card-excerpt">{todo.content}</div>

                      {analyzing && (
                        <div className="task-card-ai-shimmer">
                          <span className="task-card-ai-dot" aria-hidden="true" />
                          <span className="task-card-ai-text">
                            {todo.toolTrace.length > 0
                              ? `AI 正在检索分析中（已调用 ${todo.toolTrace.length} 次工具）…`
                              : 'AI 正在分析上下文与检索项目资料…'}
                          </span>
                        </div>
                      )}

                      {linkedProjects.length > 0 && (
                        <div className="tag-row">
                          {linkedProjects.slice(0, 2).map((proj) => (
                            <span key={proj.id} className="proj-pill">
                              {proj.name}
                            </span>
                          ))}
                          {linkedProjects.length > 2 && <span className="proj-pill">+{linkedProjects.length - 2}</span>}
                        </div>
                      )}

                      <div className="task-card-foot">
                        <span className="task-card-foot-left">
                          {isMulti && (
                            <span className="task-card-check" aria-hidden="true">
                              <Check size={10} strokeWidth={3} />
                            </span>
                          )}
                          <span className="task-card-source">{sourceLabel(todo)}</span>
                        </span>
                        {(usage || todo.messages.length > 1) && (
                          <span className="task-card-foot-right">
                            {usage && (
                              <span
                                className={`mono task-card-tokens${analyzing ? ' is-live' : ''}`}
                                title={formatUsageSummaryTitle(usage, todo.toolTrace.length)}
                              >
                                {formatTokenCompact(usage.totalTokens)} tokens
                              </span>
                            )}
                            {todo.messages.length > 1 && (
                              <span className="task-card-msg-count">
                                <MessageSquare size={11} />
                                {todo.messages.length} 条讨论
                              </span>
                            )}
                          </span>
                        )}
                      </div>
                    </button>
                  );
                })}
              </div>
            ))
          )}
        </ScrollArea>
      </div>

      {/* Right Detail Pane */}
      {selected ? (
        <TodoDetail key={selected.id} todo={selected} nowMs={nowMs} />
      ) : !allRequiredReady ? (
        <div className="empty-state onboarding-canvas">
          <ul className="onboarding-list" aria-label="初始化步骤">
            <li>
              <button
                type="button"
                className={`onboarding-row${sourceReady ? ' is-done' : ''}`}
                onClick={() => openSettings('source')}
              >
                <Database size={15} className="onboarding-icon" />
                <span className="onboarding-label">连接本机钉钉</span>
                <span className="onboarding-tail">
                  {sourceReady ? (
                    <Check size={15} className="onboarding-check" />
                  ) : (
                    <ArrowRight size={14} className="onboarding-arrow" />
                  )}
                </span>
              </button>
            </li>

            <li>
              <button
                type="button"
                className={`onboarding-row${engineReady ? ' is-done' : ''}`}
                onClick={() => openSettings('providers')}
              >
                <Sparkles size={15} className="onboarding-icon" />
                <span className="onboarding-label">配置 AI 模型</span>
                <span className="onboarding-tail">
                  {engineReady ? (
                    <Check size={15} className="onboarding-check" />
                  ) : (
                    <ArrowRight size={14} className="onboarding-arrow" />
                  )}
                </span>
              </button>
            </li>

            <li>
              <button
                type="button"
                className={`onboarding-row is-optional${hasProjects ? ' is-done' : ''}`}
                onClick={() => setPage('projects')}
              >
                <FolderGit2 size={15} className="onboarding-icon" />
                <span className="onboarding-label">
                  添加本地项目
                  <span className="onboarding-optional">可选</span>
                </span>
                <span className="onboarding-tail">
                  {hasProjects ? (
                    <Check size={15} className="onboarding-check" />
                  ) : (
                    <ArrowRight size={14} className="onboarding-arrow" />
                  )}
                </span>
              </button>
            </li>

            <li>
              <button
                type="button"
                className={`onboarding-row${settings.autoRecognizeUnbound ? ' is-optional' : ''}${hasEnabledBindings ? ' is-done' : ''}`}
                onClick={() => setPage('bindings')}
              >
                <Link2 size={15} className="onboarding-icon" />
                <span className="onboarding-label">
                  关联会话
                  {settings.autoRecognizeUnbound && <span className="onboarding-optional">可选</span>}
                </span>
                <span className="onboarding-tail">
                  {hasEnabledBindings ? (
                    <Check size={15} className="onboarding-check" />
                  ) : (
                    <ArrowRight size={14} className="onboarding-arrow" />
                  )}
                </span>
              </button>
            </li>
          </ul>
        </div>
      ) : todos.length === 0 ? (
        <div className="empty-state onboarding-canvas">
          {sourceListening ? (
            !settings.autoRecognizeUnbound && !hasEnabledBindings ? (
              <button type="button" className="onboarding-status-btn" onClick={() => setPage('bindings')}>
                <AlertCircle size={15} className="onboarding-warn-icon" />
                <span>白名单模式下尚未启用任何会话</span>
                <ArrowRight size={14} className="onboarding-arrow" />
              </button>
            ) : (
              <div className="onboarding-ready">
                <Check size={15} className="onboarding-check" />
                <span>
                  {settings.autoRecognizeUnbound
                    ? '正在监听钉钉，等待新提问'
                    : `白名单监听中（${enabledBindingsCount} 个会话）`}
                </span>
              </div>
            )
          ) : (
            <button
              type="button"
              className="onboarding-status-btn"
              onClick={() => openSettings('source')}
              title={source.error || source.pauseReason || '查看钉钉数据源状态'}
            >
              {source.paused || source.error ? (
                <AlertCircle size={15} className="onboarding-warn-icon" />
              ) : (
                <RefreshCw size={14} className="onboarding-icon spin" />
              )}
              <span>{source.paused ? '监听已暂停' : source.error ? '钉钉库未就绪' : '正在连接钉钉…'}</span>
              <ArrowRight size={14} className="onboarding-arrow" />
            </button>
          )}
        </div>
      ) : (
        <div className="empty-state">
          <InboxIcon size={34} />
          <h3>选择左侧任务查看分析与建议回复</h3>
        </div>
      )}

      {exportMenuOpen &&
        createPortal(
          <div
            ref={exportMenuRef}
            id={exportMenuId}
            tabIndex={-1}
            className="desk-export-menu"
            role="menu"
            aria-label={selectedIds.length > 0 ? '导出已选任务' : '导出当前列表任务'}
            style={{ top: exportMenuPos.top, left: exportMenuPos.left }}
          >
            <div className="desk-export-menu-scope">
              {selectedIds.length > 0
                ? `已选 ${selectedIds.length} 条 · 标题与建议回复`
                : `当前列表 ${filtered.length} 条 · 标题与建议回复`}
            </div>
            <button
              type="button"
              role="menuitem"
              disabled={exportScopeIds.length === 0 || bulkDisabled}
              onClick={() => void runTaskExport('copy', exportScopeIds, buildCurrentScopeHeading())}
            >
              <Copy size={13} />
              <span>一键复制 Markdown</span>
            </button>
            <button
              type="button"
              role="menuitem"
              disabled={exportScopeIds.length === 0 || bulkDisabled}
              onClick={() =>
                void runTaskExport(
                  'save',
                  exportScopeIds,
                  buildCurrentScopeHeading(),
                  selectedIds.length > 0 ? `${deskTab}-selected` : deskTab,
                )
              }
            >
              <FileDown size={13} />
              <span>保存为 .md 文件</span>
            </button>
          </div>,
          document.body,
        )}

      {ctxMenu &&
        createPortal(
          (() => {
            const pos = positionContextMenu(ctxMenu.x, ctxMenu.y, 216, ctxIsRestorable ? 172 : 208);
            const suffix = ctxTargetIds.length > 1 ? `所选 ${ctxTargetIds.length} 个任务` : '';
            const exportHeading =
              ctxTargetIds.length > 1 ? `已选任务 · ${DESK_TAB_LABELS[deskTab]}` : `${DESK_TAB_LABELS[deskTab]}任务`;
            return (
              <div
                className="context-menu"
                role="menu"
                style={{ left: pos.left, top: pos.top, transformOrigin: pos.origin }}
                onContextMenu={(event) => event.preventDefault()}
              >
                <button
                  type="button"
                  role="menuitem"
                  disabled={bulkDisabled}
                  onClick={() => void runTaskExport('copy', ctxTargetIds, exportHeading)}
                >
                  <Copy size={13} />
                  {suffix ? `复制${suffix}` : '复制任务与回复'}
                </button>
                <button
                  type="button"
                  role="menuitem"
                  disabled={bulkDisabled}
                  onClick={() => void runTaskExport('save', ctxTargetIds, exportHeading, `${deskTab}-selected`)}
                >
                  <FileDown size={13} />
                  {suffix ? `保存${suffix} (.md)` : '保存为 .md'}
                </button>
                <div className="context-menu-sep" />
                {ctxIsRestorable ? (
                  <button
                    type="button"
                    role="menuitem"
                    disabled={bulkDisabled}
                    onClick={() => void runBulkAction(ctxTargetIds, 'restore')}
                  >
                    <RotateCcw size={13} />
                    {suffix ? `还原${suffix}` : '还原任务'}
                  </button>
                ) : (
                  <>
                    <button
                      type="button"
                      role="menuitem"
                      disabled={bulkDisabled}
                      onClick={() => void runBulkAction(ctxTargetIds, 'complete')}
                    >
                      <CheckCircle2 size={13} />
                      {suffix ? `完成${suffix}` : '完成任务'}
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      disabled={bulkDisabled}
                      onClick={() => void runBulkAction(ctxTargetIds, 'void')}
                    >
                      <Ban size={13} />
                      {suffix ? `作废${suffix}` : '作废任务'}
                    </button>
                  </>
                )}
                <div className="context-menu-sep" />
                <button
                  type="button"
                  role="menuitem"
                  className="danger"
                  disabled={bulkDisabled}
                  onClick={() => void runBulkAction(ctxTargetIds, 'delete')}
                >
                  <Trash2 size={13} />
                  {suffix ? `删除${suffix}` : '删除任务'}
                </button>
              </div>
            );
          })(),
          document.body,
        )}
    </div>
  );
}
