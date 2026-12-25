import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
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
  RotateCcw,
  ShieldCheck,
  Square,
  Terminal,
  Trash2,
} from 'lucide-react';
import { isTauriRuntime, rpc } from '../bridge';
import {
  INTENT_META,
  formatDateTime,
  formatDuration,
  formatRelativeTime,
  formatTime,
  isActiveStatus,
  isRunningStatus,
  sourceLabel,
  triggerLabel,
} from '../lib';
import { useApp } from '../state';
import { normalizeUsage } from '../usage';
import type { AuditExportResult, Todo } from '../../shared/api';
import { MarkdownText } from './MarkdownText';
import { ProjectPicker } from './ProjectPicker';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { StatusPill } from './StatusPill';
import { TokenUsagePill } from './TokenUsagePill';

const REPLY_DEFAULT_MIN_HEIGHT = 220;
const REPLY_AUTO_MAX_HEIGHT = 440;

export function TodoDetail({ todo, nowMs }: { todo: Todo; nowMs?: number }) {
  const copyText = useApp((s) => s.copyText);
  const saveDraft = useApp((s) => s.saveDraft);
  const completeTodo = useApp((s) => s.completeTodo);
  const voidTodo = useApp((s) => s.voidTodo);
  const stopTodo = useApp((s) => s.stopTodo);
  const recheckTodo = useApp((s) => s.recheckTodo);
  const deleteTodo = useApp((s) => s.deleteTodo);
  const auditEnabled = useApp((s) => s.settings.auditEnabled);
  const toast = useApp((s) => s.toast);

  const [draft, setDraft] = useState(todo.replyDraft ?? '');
  const [subTab, setSubTab] = useState<'evidence' | 'timeline'>('evidence');
  const [busy, setBusy] = useState(false);
  const [traceOpen, setTraceOpen] = useState(false);
  const [exportMenuOpen, setExportMenuOpen] = useState(false);
  const [exportRedact, setExportRedact] = useState(true);
  const [exportRedactProjects, setExportRedactProjects] = useState(false);
  const [exportingMode, setExportingMode] = useState<'save' | 'copy' | null>(null);
  const exportWrapRef = useRef<HTMLDivElement | null>(null);
  const replyTextareaRef = useRef<HTMLTextAreaElement | null>(null);
  const lastAutoHeightRef = useRef<number | null>(null);
  const manuallyResizedRef = useRef(false);
  const dirtyRef = useRef(false);
  const draftRef = useRef(todo.replyDraft ?? '');
  const lastServerDraftRef = useRef(todo.replyDraft ?? '');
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
    if (!dirtyRef.current && incoming !== lastServerDraftRef.current) {
      lastServerDraftRef.current = incoming;
      draftRef.current = incoming;
      setDraft(incoming);
      setAutoFitTick((n) => n + 1);
    }
  }, [todo.replyDraft]);

  const flushDraft = async (): Promise<boolean> => {
    if (!dirtyRef.current) return true;
    const value = draftRef.current;
    if (value === lastServerDraftRef.current) {
      dirtyRef.current = false;
      return true;
    }
    const ok = await saveDraft(todo.id, value);
    if (!ok) return false;
    lastServerDraftRef.current = value;
    if (draftRef.current === value) dirtyRef.current = false;
    return true;
  };

  const flushRef = useRef(flushDraft);
  flushRef.current = flushDraft;
  useEffect(
    () => () => {
      // 切换/关闭详情面板时兜底保存尚未失焦的草稿
      void flushRef.current();
    },
    [],
  );

  const runAction = async (fn: () => Promise<unknown>) => {
    if (busy) return;
    setBusy(true);
    try {
      await fn();
    } finally {
      setBusy(false);
    }
  };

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
      }
    });

  const clearDirtyDraft = useCallback(() => {
    dirtyRef.current = false;
  }, []);

  const handleVoid = () =>
    void runAction(async () => {
      clearDirtyDraft();
      await voidTodo(todo.id);
    });

  const handleStop = () =>
    void runAction(async () => {
      clearDirtyDraft();
      await stopTodo(todo.id);
    });

  const handleRecheck = () =>
    void runAction(async () => {
      clearDirtyDraft();
      lastServerDraftRef.current = '';
      draftRef.current = '';
      setDraft('');
      await recheckTodo(todo.id);
    });

  const intentMeta = INTENT_META[todo.intent] ?? INTENT_META.general;
  const active = isActiveStatus(todo.status);
  const running = isRunningStatus(todo.status);
  const usage = normalizeUsage(todo.usage);
  const imageCount = new Set([...(todo.images ?? []), ...todo.messages.flatMap((m) => m.images ?? [])]).size;
  useEffect(() => {
    setTraceOpen(false);
    setExportMenuOpen(false);
  }, [todo.id]);

  useEffect(() => {
    if (!exportMenuOpen) return;
    const onPointerDown = (e: MouseEvent) => {
      if (exportWrapRef.current && !exportWrapRef.current.contains(e.target as Node)) {
        setExportMenuOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setExportMenuOpen(false);
    };
    document.addEventListener('mousedown', onPointerDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onPointerDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [exportMenuOpen]);

  const handleExportTodo = async (mode: 'save' | 'copy') => {
    if (exportingMode) return;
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
      setExportMenuOpen(false);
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
      setExportingMode(null);
    }
  };

  return (
    <section className="detail-pane">
      {/* Action-First Sticky Header */}
      <div className="detail-sticky-head">
        <div className="detail-head-main">
          <div className="detail-meta-row">
            <span className={`badge ${intentMeta.cls}`}>{intentMeta.label}</span>
            <StatusPill status={todo.status} />
            <span className="proj-pill">{triggerLabel(todo.trigger)}</span>
            {todo.routingMode === 'fallback' && <span className="proj-pill fallback">全量项目兜底命中</span>}
            {todo.routingMode === 'unassigned' && <span className="proj-pill fallback">未匹配项目</span>}
            {imageCount > 0 && (
              <span className="proj-pill" title="消息附带的截图/图片会随请求一起发送给多模态模型">
                <ImageIcon size={11} />含 {imageCount} 张图片
              </span>
            )}
            <span>·</span>
            <span>{sourceLabel(todo)}</span>
            {usage && (
              <TokenUsagePill
                usage={usage}
                toolCalls={todo.toolTrace.length}
                model={todo.usageModel || undefined}
                live={todo.status === 'detecting'}
              />
            )}
            {todo.durationMs ? (
              <>
                <span>·</span>
                <span>分析耗时 {formatDuration(todo.durationMs)}</span>
              </>
            ) : null}
            {todo.status === 'done' && todo.completedAt ? (
              <>
                <span>·</span>
                <span title={formatDateTime(todo.completedAt)}>
                  完成于 {formatRelativeTime(todo.completedAt, nowMs)}
                </span>
              </>
            ) : null}
          </div>
          <h2 className="detail-title">{todo.title || todo.content}</h2>
          <div className="detail-meta-row">
            <ProjectPicker
              todo={todo}
              onProjectsReassigned={() => {
                clearDirtyDraft();
                if (active) {
                  lastServerDraftRef.current = '';
                  draftRef.current = '';
                  setDraft('');
                }
              }}
            />
          </div>
        </div>

        <div className="detail-actions">
          <button type="button" className="btn primary" disabled={!draft.trim()} onClick={() => void handleCopyReply()}>
            <Copy size={14} />
            复制答案
          </button>

          {running && (
            <button
              type="button"
              className="btn danger"
              disabled={busy}
              onClick={handleStop}
              title="立即停止正在进行的分析，之后可更换项目并重新分析"
            >
              <Square size={12} fill="currentColor" />
              停止分析
            </button>
          )}
          {active ? (
            <>
              <button
                type="button"
                className="btn soft"
                disabled={busy}
                onClick={handleComplete}
                title={running ? '标记完成并立即停止当前 AI 分析' : '标记任务已完成'}
              >
                <CheckCircle2 size={14} />
                任务完成
              </button>
              <button
                type="button"
                className="btn"
                disabled={busy}
                onClick={handleVoid}
                title={running ? '作废并立即停止当前 AI 分析' : '标记为作废（非有效需求或已无需处理）'}
              >
                <Ban size={14} />
                作废
              </button>
              {!running && (
                <button
                  type="button"
                  className="btn"
                  disabled={busy}
                  onClick={handleRecheck}
                  title="基于当前关联项目与最新讨论时间线重新检索资料并生成回复"
                >
                  <RotateCcw size={14} />
                  重新分析
                </button>
              )}
            </>
          ) : (
            <button type="button" className="btn" disabled={busy} onClick={handleRecheck}>
              <RotateCcw size={14} />
              重新分析
            </button>
          )}

          {auditEnabled && (
            <div className="audit-todo-wrap" ref={exportWrapRef}>
              <button
                type="button"
                className="btn"
                title="导出本任务的前后聊天记录、AI 分析快照与你的后续回复 (.md)"
                onClick={() => setExportMenuOpen((v) => !v)}
              >
                <FileDown size={14} />
                导出复盘
              </button>
              {exportMenuOpen && (
                <div className="audit-todo-popover" role="dialog" aria-label="导出单任务复盘">
                  <label className="audit-opt-check">
                    <input type="checkbox" checked={exportRedact} onChange={(e) => setExportRedact(e.target.checked)} />
                    <ShieldCheck size={13} style={{ color: 'var(--accent)' }} />
                    <span>脱敏导出（人名/群名/路径/凭据）</span>
                  </label>
                  {exportRedact && (
                    <label className="audit-opt-check">
                      <input
                        type="checkbox"
                        checked={exportRedactProjects}
                        onChange={(e) => setExportRedactProjects(e.target.checked)}
                      />
                      <span>同时脱敏项目名</span>
                    </label>
                  )}
                  <div className="audit-todo-popover-actions">
                    <button
                      type="button"
                      className="btn sm"
                      disabled={Boolean(exportingMode)}
                      onClick={() => void handleExportTodo('copy')}
                    >
                      <Copy size={12} />
                      {exportingMode === 'copy' ? '复制中...' : '复制 .md'}
                    </button>
                    <button
                      type="button"
                      className="btn primary sm"
                      disabled={Boolean(exportingMode)}
                      onClick={() => void handleExportTodo('save')}
                    >
                      <FileDown size={12} />
                      {exportingMode === 'save' ? '保存中...' : '保存 .md'}
                    </button>
                  </div>
                </div>
              )}
            </div>
          )}
        </div>
      </div>

      {/* Scrollable Body */}
      <ScrollArea layout="fill" viewportClassName="detail-scroll">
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
          </div>

          <textarea
            ref={replyTextareaRef}
            className="reply-textarea"
            value={draft}
            onChange={(e) => {
              dirtyRef.current = true;
              draftRef.current = e.target.value;
              setDraft(e.target.value);
              fitReplyHeight();
            }}
            onBlur={() => void flushDraft()}
            placeholder={
              running
                ? '正在生成回复...'
                : todo.status === 'stopped'
                  ? '分析已停止，点击「重新分析」'
                  : '可微调回复内容，失焦自动保存'
            }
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
            <ScrollArea axis="x" viewportAs="pre" viewportClassName="mono">
              {todo.sqlSnippet}
            </ScrollArea>
          </div>
        )}

        {/* Evidence vs Discussion Timeline */}
        <div className="panel-card">
          <div className="panel-head">
            <Segmented
              value={subTab}
              onChange={setSubTab}
              options={[
                { value: 'evidence', label: 'AI 路由与分析' },
                {
                  value: 'timeline',
                  label: '钉钉讨论时间线',
                  count: Math.max(1, todo.messages.length),
                },
              ]}
            />
            <button
              type="button"
              className="btn sm ghost"
              disabled={busy}
              onClick={() => {
                if (window.confirm('确定要永久删除这条任务记录吗？此操作不可恢复。')) {
                  dirtyRef.current = false;
                  void runAction(async () => {
                    await deleteTodo(todo.id);
                  });
                }
              }}
              title="永久删除该记录"
            >
              <Trash2 size={13} />
              删除
            </button>
          </div>

          {subTab === 'evidence' ? (
            <>
              {todo.routingReason && (
                <div className="routing-banner">
                  <Compass size={15} style={{ color: 'var(--accent)', flexShrink: 0, marginTop: 2 }} />
                  <div>
                    <strong>路由与归并判断：</strong>
                    {todo.routingReason}
                  </div>
                </div>
              )}

              {todo.contextSummary && (
                <div className="routing-banner">
                  <MessageSquare size={15} style={{ color: 'var(--accent)', flexShrink: 0, marginTop: 2 }} />
                  <div>
                    <strong>会话前文背景：</strong>
                    {todo.contextSummary}
                  </div>
                </div>
              )}

              {todo.reportMd ? (
                <MarkdownText text={todo.reportMd} />
              ) : (
                <p style={{ margin: 0, color: 'var(--text-3)', fontSize: 12.5 }}>
                  {running
                    ? '正在检索本地项目资料...'
                    : todo.status === 'stopped'
                      ? '分析已停止，点击「重新分析」继续。'
                      : '暂无分析报告。'}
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
              {(todo.messages.length > 0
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
                  ]
              ).map((m) => (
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
                    {m.content}
                    {(m.images?.length ?? 0) > 0 && (
                      <div className="timeline-images-note">
                        <ImageIcon size={11} />
                        附带 {m.images!.length} 张图片（已发送给 AI）
                      </div>
                    )}
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </ScrollArea>
    </section>
  );
}
