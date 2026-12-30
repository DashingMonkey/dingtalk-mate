import { useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import {
  AlertCircle,
  ArrowRight,
  Ban,
  Check,
  CheckCircle2,
  Database,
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
import {
  INTENT_META,
  formatDateTime,
  formatRelativeTime,
  isActiveStatus,
  isModelReady,
  sourceLabel,
  taskMessageTime,
} from '../lib';
import { type DeskTab, useApp } from '../state';
import { formatTokenCompact, formatUsageSummaryTitle, normalizeUsage } from '../usage';
import type { TaskIntent, Todo } from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { StatusPill } from './StatusPill';
import { TodoDetail } from './TodoDetail';

const FILTER_INTENTS: TaskIntent[] = ['bug', 'field', 'feasibility', 'sql', 'general'];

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

interface ContextMenuState {
  x: number;
  y: number;
  todoId: string;
}

export function Inbox() {
  const todos = useApp((s) => s.todos);
  const projects = useApp((s) => s.projects);
  const bindings = useApp((s) => s.bindings);
  const source = useApp((s) => s.source);
  const model = useApp((s) => s.model);
  const setPage = useApp((s) => s.setPage);
  const openSettings = useApp((s) => s.openSettings);
  const deskTab = useApp((s) => s.deskTab);
  const setDeskTab = useApp((s) => s.setDeskTab);
  const intentFilter = useApp((s) => s.intentFilter);
  const setIntentFilter = useApp((s) => s.setIntentFilter);
  const searchQuery = useApp((s) => s.searchQuery);
  const setSearchQuery = useApp((s) => s.setSearchQuery);
  const selectedId = useApp((s) => s.selectedId);
  const selectTodo = useApp((s) => s.selectTodo);
  const completeTodos = useApp((s) => s.completeTodos);
  const voidTodos = useApp((s) => s.voidTodos);
  const deleteTodos = useApp((s) => s.deleteTodos);
  const restoreTodos = useApp((s) => s.restoreTodos);

  const [multiSelected, setMultiSelected] = useState<Set<string>>(() => new Set());
  const [anchorId, setAnchorId] = useState<string | null>(null);
  const [ctxMenu, setCtxMenu] = useState<ContextMenuState | null>(null);
  const [acting, setActing] = useState(false);
  const confirmingDeleteRef = useRef(false);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const listRootRef = useRef<HTMLDivElement>(null);

  // 定时刷新相对时间显示（刚刚 / X 分钟前），避免页面空闲时时间停滞
  useEffect(() => {
    const timer = window.setInterval(() => setNowMs(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, []);

  const counts = {
    active: todos.filter((t) => isActiveStatus(t.status)).length,
    done: todos.filter((t) => t.status === 'done').length,
    voided: todos.filter((t) => t.status === 'voided').length,
    ignored: todos.filter((t) => t.status === 'ignored').length,
  };

  const tabTodos = useMemo(
    () =>
      todos
        .filter((t) => matchTab(t, deskTab))
        .sort((a, b) => taskMessageTime(b) - taskMessageTime(a) || b.createdAt - a.createdAt),
    [todos, deskTab],
  );
  const intentCount = (intent: TaskIntent) => tabTodos.filter((t) => t.intent === intent).length;
  const visibleIntents = FILTER_INTENTS.filter((intent) => intent === intentFilter || intentCount(intent) > 0);

  const q = searchQuery.trim().toLowerCase();
  const filtered = tabTodos.filter((t) => {
    if (intentFilter !== 'all' && t.intent !== intentFilter) return false;
    if (q) {
      const hay = `${t.title} ${t.content} ${t.convTitle} ${t.senderName} ${t.replyDraft ?? ''}`.toLowerCase();
      if (!hay.includes(q)) return false;
    }
    return true;
  });

  const selected = filtered.find((t) => t.id === selectedId) ?? filtered[0] ?? null;
  const orderedIds = filtered.map((t) => t.id);
  const selectedIds = orderedIds.filter((id) => multiSelected.has(id));
  const allSelected = filtered.length > 0 && selectedIds.length === filtered.length;

  // 保证 selectedId 始终指向当前展示项，避免排序/状态变化后视图与选中状态脱节
  useEffect(() => {
    if (selected && selected.id !== selectedId) selectTodo(selected.id);
  }, [selected, selectedId, selectTodo]);

  // 切换标签 / 筛选 / 搜索时清理多选状态
  useEffect(() => {
    setMultiSelected(new Set());
    setAnchorId(null);
    setCtxMenu(null);
  }, [deskTab, intentFilter, searchQuery]);

  // 已选任务全部离开当前列表时清理多选
  useEffect(() => {
    if (multiSelected.size > 0 && selectedIds.length === 0) {
      setMultiSelected(new Set());
      setAnchorId(null);
    }
  }, [multiSelected.size, selectedIds.length]);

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
    if (ids.length === 0 || acting || confirmingDeleteRef.current) return;
    if (action === 'delete') {
      const prompt =
        ids.length > 1
          ? `确定要永久删除所选的 ${ids.length} 条任务记录吗？此操作不可恢复。`
          : '确定要永久删除这条任务记录吗？此操作不可恢复。';
      setCtxMenu(null);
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
      if (!confirmed) return;
    }
    setActing(true);
    setCtxMenu(null);
    const ok =
      action === 'complete'
        ? await completeTodos(ids)
        : action === 'void'
          ? await voidTodos(ids)
          : action === 'restore'
            ? await restoreTodos(ids)
            : await deleteTodos(ids);
    setActing(false);
    if (ok) {
      setMultiSelected(new Set());
      setAnchorId(null);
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

  const engineReady = isModelReady(model);
  const sourceReady = source.configured || source.ok;
  const hasProjects = projects.length > 0;
  const allRequiredReady = sourceReady && hasProjects && engineReady;
  const sourceListening = source.ok && !source.paused;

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
          if (ctxMenu) {
            setCtxMenu(null);
            return;
          }
          if (multiSelected.size > 0) clearMultiSelect();
        } else if ((event.key === 'Delete' || event.key === 'Backspace') && selectedIds.length > 0) {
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
            onChange={(tab) => {
              setDeskTab(tab);
              setIntentFilter('all');
            }}
            options={[
              { value: 'active', label: '进行中', count: counts.active },
              { value: 'done', label: '已完成', count: counts.done },
              { value: 'voided', label: '已作废', count: counts.voided },
              { value: 'ignored', label: '已过滤', count: counts.ignored },
            ]}
          />

          <div className="search-box">
            <Search size={14} />
            <input
              className="input"
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
              placeholder="搜索任务、群聊或联系人..."
            />
          </div>

          {deskTab !== 'ignored' && (
            <div className="intent-chips">
              <button
                type="button"
                className={`chip-btn${intentFilter === 'all' ? ' active' : ''}`}
                onClick={() => setIntentFilter('all')}
              >
                全部
                <span className="chip-count">{tabTodos.length}</span>
              </button>
              {visibleIntents.map((intent) => {
                const meta = INTENT_META[intent];
                return (
                  <button
                    key={intent}
                    type="button"
                    className={`chip-btn${intentFilter === intent ? ' active' : ''}`}
                    onClick={() => setIntentFilter(intent)}
                  >
                    {meta.label}
                    <span className="chip-count">{intentCount(intent)}</span>
                  </button>
                );
              })}
            </div>
          )}

          {filtered.length > 1 && (
            <div
              className={`multi-select-hint${selectedIds.length > 0 ? ' is-hidden' : ''}`}
              aria-hidden={selectedIds.length > 0}
            >
              Ctrl/⌘ 点击或 Shift 点击可多选 · 右键可完成、作废或删除
            </div>
          )}
        </div>

        {selectedIds.length > 0 && (
          <div className="batch-select-bar" role="toolbar" aria-label="批量操作">
            <span className="batch-select-count">已选 {selectedIds.length} 项</span>
            <span className="spacer" />
            <button type="button" className="tool-chip" onClick={toggleSelectAll}>
              {allSelected ? '取消全选' : '全选'}
            </button>
            {deskTab !== 'active' && (
              <button
                type="button"
                className="tool-chip"
                disabled={acting}
                onClick={() => void runBulkAction(selectedIds, 'restore')}
              >
                <RotateCcw size={11} />
                还原所选
              </button>
            )}
            <button
              type="button"
              className="tool-chip danger-chip"
              disabled={acting}
              onClick={() => void runBulkAction(selectedIds, 'delete')}
            >
              <Trash2 size={11} />
              删除所选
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
            </div>
          ) : (
            filtered.map((todo) => {
              const intent = INTENT_META[todo.intent] ?? INTENT_META.general;
              const linkedProjects = todo.projectIds
                .map((pid) => projects.find((p) => p.id === pid))
                .filter((p): p is NonNullable<typeof p> => Boolean(p));
              const isMulti = multiSelected.has(todo.id);
              const analyzing = todo.status === 'detecting';
              const msgTs = taskMessageTime(todo);
              const timeTitle =
                todo.status === 'done' && todo.completedAt
                  ? `消息时间：${formatDateTime(msgTs)}\n完成时间：${formatDateTime(todo.completedAt)}`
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
                      {todo.routingMode === 'unassigned' && <span className="proj-pill fallback">待选项目</span>}
                    </div>
                    <span className="task-card-time" title={timeTitle}>
                      {formatRelativeTime(msgTs, nowMs)}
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
            })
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
                className={`onboarding-row${hasProjects ? ' is-done' : ''}`}
                onClick={() => setPage('projects')}
              >
                <FolderGit2 size={15} className="onboarding-icon" />
                <span className="onboarding-label">添加本地项目</span>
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
                className={`onboarding-row is-optional${bindings.length > 0 ? ' is-done' : ''}`}
                onClick={() => setPage('bindings')}
              >
                <Link2 size={15} className="onboarding-icon" />
                <span className="onboarding-label">
                  关联会话
                  <span className="onboarding-optional">可选</span>
                </span>
                <span className="onboarding-tail">
                  {bindings.length > 0 ? (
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
            <div className="onboarding-ready">
              <Check size={15} className="onboarding-check" />
              <span>正在监听钉钉，等待新提问</span>
            </div>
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

      {ctxMenu &&
        createPortal(
          (() => {
            const pos = positionContextMenu(ctxMenu.x, ctxMenu.y, 200, ctxIsRestorable ? 86 : 124);
            const suffix = ctxTargetIds.length > 1 ? `所选 ${ctxTargetIds.length} 个任务` : '';
            return (
              <div
                className="context-menu"
                role="menu"
                style={{ left: pos.left, top: pos.top, transformOrigin: pos.origin }}
                onContextMenu={(event) => event.preventDefault()}
              >
                {ctxIsRestorable ? (
                  <button
                    type="button"
                    role="menuitem"
                    disabled={acting}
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
                      disabled={acting}
                      onClick={() => void runBulkAction(ctxTargetIds, 'complete')}
                    >
                      <CheckCircle2 size={13} />
                      {suffix ? `完成${suffix}` : '完成任务'}
                    </button>
                    <button
                      type="button"
                      role="menuitem"
                      disabled={acting}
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
                  disabled={acting}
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
