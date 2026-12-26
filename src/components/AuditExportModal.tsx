import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Copy, FileDown, RefreshCw, Search, ShieldCheck, User, Users, X } from 'lucide-react';
import type { AuditConversationSummary, AuditExportResult } from '../../shared/api';
import { isTauriRuntime, rpc } from '../bridge';
import { formatRelativeTime } from '../lib';
import { useApp } from '../state';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';

type DaysChoice = '30' | '7' | '3' | '1';
type KindFilter = 'all' | 'group' | 'single';

function convSource(c: AuditConversationSummary): string {
  return c.source?.trim() || 'dingtalk:main';
}

function convKey(c: AuditConversationSummary): string {
  return `${convSource(c)}::${c.cid}`;
}

function triggerBrowserDownload(filename: string, content: string) {
  const blob = new Blob([content], { type: 'text/markdown;charset=utf-8' });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  URL.revokeObjectURL(url);
}

/**
 * 批量复盘导出弹窗（仅在设置 → 高级选项开启「诊断审计」后可用）：
 * 扫描近 N 天（默认 30 天）本机钉钉有消息的单聊/群聊，支持自由勾选、脱敏并导出单一结构化 .md 文件。
 */
export function AuditExportModal() {
  const open = useApp((s) => s.auditExportOpen);
  const auditEnabled = useApp((s) => s.settings.auditEnabled);
  const close = useApp((s) => s.closeAuditExport);
  const toast = useApp((s) => s.toast);

  const [days, setDays] = useState<DaysChoice>('30');
  const daysNum = Number(days);
  const [kindFilter, setKindFilter] = useState<KindFilter>('all');
  const [query, setQuery] = useState('');
  const [includeBots, setIncludeBots] = useState(false);
  const [redact, setRedact] = useState(true);
  const [redactProjects, setRedactProjects] = useState(false);
  const [compact, setCompact] = useState(true);

  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [conversations, setConversations] = useState<AuditConversationSummary[]>([]);
  const [selected, setSelected] = useState<Set<string>>(() => new Set());
  const [exporting, setExporting] = useState<'save' | 'copy' | null>(null);
  const latestReqIdRef = useRef(0);
  const modalSessionRef = useRef(0);

  const fetchList = useCallback(async (targetDays: number, withBots: boolean) => {
    const reqId = ++latestReqIdRef.current;
    setLoading(true);
    setLoadError(null);
    try {
      const list = await rpc<AuditConversationSummary[]>('audit.listConversations', {
        days: targetDays,
        includeBots: withBots,
      });
      if (reqId !== latestReqIdRef.current) return;
      setConversations(list);
      setSelected((prev) => {
        if (prev.size === 0) return prev;
        const valid = new Set(list.map(convKey));
        const next = new Set<string>();
        for (const id of prev) {
          if (valid.has(id)) next.add(id);
        }
        return next;
      });
    } catch (e) {
      if (reqId !== latestReqIdRef.current) return;
      setLoadError(String(e));
      setConversations([]);
      setSelected(new Set());
    } finally {
      if (reqId === latestReqIdRef.current) {
        setLoading(false);
      }
    }
  }, []);

  useEffect(() => {
    if (!open || !auditEnabled) {
      latestReqIdRef.current += 1;
      modalSessionRef.current += 1;
      setLoading(false);
      return;
    }
    void fetchList(daysNum, includeBots);
    return () => {
      latestReqIdRef.current += 1;
    };
  }, [open, auditEnabled, daysNum, includeBots, fetchList]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!exporting) close();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [open, close, exporting]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return conversations.filter((c) => {
      if (kindFilter !== 'all' && c.type !== kindFilter) return false;
      if (!q) return true;
      if (c.title.toLowerCase().includes(q)) return true;
      if (c.boundProjectNames.some((n) => n.toLowerCase().includes(q))) return true;
      return false;
    });
  }, [conversations, kindFilter, query]);

  const selectedStats = useMemo(() => {
    let convs = 0;
    let msgs = 0;
    let todos = 0;
    for (const c of conversations) {
      if (selected.has(convKey(c))) {
        convs += 1;
        msgs += c.messageCount;
        todos += c.todoCount;
      }
    }
    return { convs, msgs, todos };
  }, [conversations, selected]);

  if (!open || !auditEnabled) return null;

  const tryClose = () => {
    if (exporting) return;
    close();
  };

  const toggleKey = (key: string) => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  };

  const allFilteredSelected = filtered.length > 0 && filtered.every((c) => selected.has(convKey(c)));

  const toggleSelectAllFiltered = () => {
    setSelected((prev) => {
      const next = new Set(prev);
      if (allFilteredSelected) {
        for (const c of filtered) next.delete(convKey(c));
      } else {
        for (const c of filtered) next.add(convKey(c));
      }
      return next;
    });
  };

  const selectWithTodos = () => {
    setSelected(new Set(filtered.filter((c) => c.todoCount > 0 || c.triageCount > 0).map(convKey)));
  };

  const clearSelection = () => setSelected(new Set());

  const handleExport = async (mode: 'save' | 'copy') => {
    if (selectedStats.convs === 0 || exporting) return;
    const session = modalSessionRef.current;
    setExporting(mode);
    try {
      const ordered = conversations.filter((c) => selected.has(convKey(c)));
      const res = await rpc<AuditExportResult>('audit.exportMarkdown', {
        cids: ordered.map((c) => c.cid),
        targets: ordered.map((c) => ({ source: convSource(c), cid: c.cid })),
        days: daysNum,
        redact,
        redactProjects: redact && redactProjects,
        includeBots,
        compact,
        mode,
      });
      if (res.cancelled) return;
      if (mode === 'copy') {
        toast(
          `已复制复盘 Markdown（${res.conversationCount} 个会话 · ${res.messageCount} 条消息 · ${res.todoCount} 个任务）`,
          'success',
        );
      } else {
        if (!isTauriRuntime() && res.markdown) {
          triggerBrowserDownload(res.suggestedFilename || 'dingtalkmate-audit.md', res.markdown);
        }
        toast(
          `已导出 ${res.conversationCount} 个会话（${res.messageCount} 条消息 · ${res.todoCount} 个任务）`,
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
      if (session === modalSessionRef.current) close();
    } catch (e) {
      toast(`导出失败：${String(e)}`, 'error');
    } finally {
      setExporting(null);
    }
  };

  const groupCount = conversations.filter((c) => c.type === 'group').length;
  const singleCount = conversations.filter((c) => c.type === 'single').length;

  return (
    <div className="modal-backdrop" onMouseDown={tryClose}>
      <div
        className="modal audit-export-modal"
        role="dialog"
        aria-modal="true"
        aria-label="导出聊天与 AI 复盘记录"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="modal-head">
          <h3 style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
            <FileDown size={16} style={{ color: 'var(--accent)' }} />
            导出聊天与 AI 审计复盘 (.md)
          </h3>
          <button
            type="button"
            className="win-btn"
            aria-label="关闭导出弹窗"
            disabled={Boolean(exporting)}
            onClick={tryClose}
          >
            <X size={15} />
          </button>
        </div>

        <div className="audit-toolbar">
          <div className="audit-toolbar-row">
            <Segmented<DaysChoice>
              value={days}
              onChange={(v) => setDays(v)}
              options={[
                { value: '30', label: '近 30 天' },
                { value: '7', label: '近 7 天' },
                { value: '3', label: '近 3 天' },
                { value: '1', label: '近 1 天' },
              ]}
            />
            <Segmented<KindFilter>
              value={kindFilter}
              onChange={(v) => setKindFilter(v)}
              options={[
                { value: 'all', label: `全部 (${conversations.length})` },
                { value: 'group', label: `群聊 (${groupCount})` },
                { value: 'single', label: `单聊 (${singleCount})` },
              ]}
            />
            <span className="spacer" />
            <button
              type="button"
              className="btn sm"
              disabled={loading}
              onClick={() => void fetchList(daysNum, includeBots)}
              title="重新扫描钉钉本地库"
            >
              <RefreshCw size={12} className={loading ? 'spin' : ''} />
              刷新
            </button>
          </div>

          <div className="audit-toolbar-row">
            <div className="audit-search-wrap">
              <Search size={13} className="audit-search-icon" />
              <input
                className="input audit-search-input"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder="筛选会话名称或关联项目..."
              />
            </div>
            <button type="button" className="btn sm" disabled={filtered.length === 0} onClick={toggleSelectAllFiltered}>
              {allFilteredSelected ? '取消全选' : `全选当前 (${filtered.length})`}
            </button>
            <button
              type="button"
              className="btn sm"
              disabled={filtered.every((c) => c.todoCount === 0 && c.triageCount === 0)}
              onClick={selectWithTodos}
              title="只勾选有任务或分诊记录的会话"
            >
              仅选有任务
            </button>
            {selected.size > 0 && (
              <button type="button" className="btn sm" onClick={clearSelection}>
                清空
              </button>
            )}
          </div>
        </div>

        <ScrollArea layout="fill" viewportClassName="audit-conv-list">
          {loading ? (
            <div className="audit-empty">正在扫描近 {days} 天本机钉钉活跃会话...</div>
          ) : loadError ? (
            <div className="audit-empty">
              <div className="error-box" style={{ maxWidth: 460, textAlign: 'left' }}>
                <strong>读取会话列表失败：</strong>
                {loadError}
              </div>
            </div>
          ) : filtered.length === 0 ? (
            <div className="audit-empty">近 {days} 天内没有符合条件的活跃会话</div>
          ) : (
            filtered.map((c) => {
              const key = convKey(c);
              const checked = selected.has(key);
              return (
                <label key={key} className={`audit-conv-item${checked ? ' checked' : ''}`}>
                  <input type="checkbox" checked={checked} onChange={() => toggleKey(key)} />
                  <span className="audit-conv-icon" aria-hidden="true">
                    {c.type === 'group' ? <Users size={14} /> : <User size={14} />}
                  </span>
                  <div className="audit-conv-main">
                    <div className="audit-conv-title-row">
                      <span className="audit-conv-title" title={c.title}>
                        {c.title}
                      </span>
                      <span className="audit-conv-kind">{c.type === 'group' ? '群聊' : '单聊'}</span>
                      {c.boundProjectNames.map((pname, idx) => (
                        <span key={`${key}-${idx}-${pname}`} className="proj-pill">
                          {pname}
                        </span>
                      ))}
                    </div>
                    <div className="audit-conv-meta">
                      <span>{c.messageCount} 条消息</span>
                      {c.myMessageCount > 0 && <span>· 我发 {c.myMessageCount} 条</span>}
                      {c.todoCount > 0 && <span>· {c.todoCount} 个任务</span>}
                      {c.triageCount > 0 && <span>· {c.triageCount} 条分诊流水</span>}
                      {c.lastMessageAt > 0 && <span>· 最近 {formatRelativeTime(c.lastMessageAt)}</span>}
                    </div>
                  </div>
                </label>
              );
            })
          )}
        </ScrollArea>

        <div className="audit-options-bar">
          <label className="audit-opt-check" title="对人名、群名、本机路径、邮箱/手机号/Token 自动匿名化替换">
            <input type="checkbox" checked={redact} onChange={(e) => setRedact(e.target.checked)} />
            <ShieldCheck size={13} style={{ color: 'var(--accent)' }} />
            <span>脱敏导出（匿名化人名、群名、路径与敏感凭据）</span>
          </label>
          {redact && (
            <label
              className="audit-opt-check"
              title="勾选后项目名也会替换为 项目_01、项目_02；不勾选则保留项目名便于排查路由"
            >
              <input type="checkbox" checked={redactProjects} onChange={(e) => setRedactProjects(e.target.checked)} />
              <span>同时脱敏项目名</span>
            </label>
          )}
          <label className="audit-opt-check" title="默认跳过钉钉机器人推送消息以减少噪音">
            <input type="checkbox" checked={includeBots} onChange={(e) => setIncludeBots(e.target.checked)} />
            <span>包含机器人消息</span>
          </label>
          <label
            className="audit-opt-check"
            title="跳过无任务/无分诊的纯聊天会话，且只保留任务与分诊前后 15 分钟聊天，大幅缩小导出体积便于 AI 完整复盘"
          >
            <input type="checkbox" checked={compact} onChange={(e) => setCompact(e.target.checked)} />
            <span>精简复盘模式（仅任务前后窗口）</span>
          </label>
        </div>

        <div className="modal-foot audit-modal-foot">
          <div className="audit-foot-summary">
            已选 <strong>{selectedStats.convs}</strong> 个会话 · 约 <strong>{selectedStats.msgs}</strong> 条消息 ·{' '}
            <strong>{selectedStats.todos}</strong> 个任务
          </div>
          <div className="audit-foot-actions">
            <button type="button" className="btn" disabled={Boolean(exporting)} onClick={tryClose}>
              取消
            </button>
            <button
              type="button"
              className="btn"
              disabled={selectedStats.convs === 0 || Boolean(exporting)}
              onClick={() => void handleExport('copy')}
            >
              <Copy size={13} />
              {exporting === 'copy' ? '生成中...' : '复制 .md'}
            </button>
            <button
              type="button"
              className="btn primary"
              disabled={selectedStats.convs === 0 || Boolean(exporting)}
              onClick={() => void handleExport('save')}
            >
              <FileDown size={13} />
              {exporting === 'save' ? '导出中...' : '导出 .md 文件'}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
