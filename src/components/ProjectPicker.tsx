import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown, FolderOpen, Search } from 'lucide-react';
import { rpc } from '../bridge';
import { canFallbackProjects } from '../lib';
import { useApp } from '../state';
import type { Todo } from '../../shared/api';
import { ScrollArea } from './ScrollArea';

/**
 * 任务关联项目胶囊 + 项目选择弹层：
 * 点击项目名弹出全量项目库（支持多选），应用后更新任务路由；
 * 选好项目后再点「重新分析」即可按新项目重新分析。
 */
export function ProjectPicker({
  todo,
  disabled = false,
  onProjectsReassigned,
}: {
  todo: Todo;
  disabled?: boolean;
  onProjectsReassigned?: () => void;
}) {
  const projects = useApp((s) => s.projects);
  const settings = useApp((s) => s.settings);
  const setTodoProjects = useApp((s) => s.setTodoProjects);
  const toast = useApp((s) => s.toast);

  const [open, setOpen] = useState(false);
  const [selected, setSelected] = useState<string[]>([]);
  const [query, setQuery] = useState('');
  const [saving, setSaving] = useState(false);
  const [coords, setCoords] = useState<{ left: number; top: number }>({ left: 8, top: 8 });
  const rootRef = useRef<HTMLDivElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const savingRef = useRef(false);
  savingRef.current = saving;
  const sessionRef = useRef(0);

  const linkedProjects = todo.projectIds
    .map((pid) => projects.find((p) => p.id === pid))
    .filter((p): p is NonNullable<typeof p> => Boolean(p));
  const currentIds = linkedProjects.map((p) => p.id);

  useEffect(() => {
    if (disabled && open && !saving) setOpen(false);
  }, [disabled, open, saving]);

  useLayoutEffect(() => {
    if (!open) return;
    const getScrollClipTop = (el: HTMLElement | null): number => {
      let cur = el?.parentElement ?? null;
      let clipTop = 0;
      while (cur) {
        const { overflowY } = window.getComputedStyle(cur);
        if (overflowY === 'auto' || overflowY === 'scroll' || overflowY === 'clip' || overflowY === 'hidden') {
          clipTop = Math.max(clipTop, cur.getBoundingClientRect().top);
        }
        cur = cur.parentElement;
      }
      return clipTop;
    };
    const reposition = () => {
      const anchorEl = rootRef.current;
      if (!anchorEl) return;
      const anchor = anchorEl.getBoundingClientRect();
      const popW = popoverRef.current?.offsetWidth || 360;
      const popH = popoverRef.current?.offsetHeight || 320;
      const margin = 8;
      const minTop = Math.max(margin, getScrollClipTop(anchorEl) + 6);
      const left = Math.max(margin, Math.min(anchor.left, window.innerWidth - popW - margin));
      const fitsBelow = anchor.bottom + 6 + popH <= window.innerHeight - margin;
      const rawTop = fitsBelow ? anchor.bottom + 6 : anchor.top - popH - 6;
      const top = Math.max(minTop, Math.min(rawTop, window.innerHeight - popH - margin));
      setCoords({ left, top });
    };
    const onResize = () => reposition();
    const onScroll = (event: Event) => {
      const anchorEl = rootRef.current;
      if (!anchorEl) return;
      const target = event.target;
      const isAncestorScroll =
        target === document || target === window || (target instanceof Node && target.contains(anchorEl));
      if (!isAncestorScroll) return;
      const anchor = anchorEl.getBoundingClientRect();
      const clipRect = target instanceof Element ? target.getBoundingClientRect() : null;
      const clipTop = clipRect ? Math.max(0, clipRect.top) : 0;
      const clipBottom = clipRect ? Math.min(window.innerHeight, clipRect.bottom) : window.innerHeight;
      const clipLeft = clipRect ? Math.max(0, clipRect.left) : 0;
      const clipRight = clipRect ? Math.min(window.innerWidth, clipRect.right) : window.innerWidth;
      if (
        anchor.bottom <= clipTop ||
        anchor.top >= clipBottom ||
        anchor.right <= clipLeft ||
        anchor.left >= clipRight
      ) {
        if (!savingRef.current) {
          setOpen(false);
          return;
        }
      }
      reposition();
    };
    reposition();
    window.addEventListener('resize', onResize);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      window.removeEventListener('resize', onResize);
      window.removeEventListener('scroll', onScroll, true);
    };
  }, [open, projects.length]);

  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (event: MouseEvent) => {
      if (saving) return;
      const target = event.target as Node;
      if (rootRef.current?.contains(target) || popoverRef.current?.contains(target)) {
        return;
      }
      setOpen(false);
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !saving) setOpen(false);
    };
    document.addEventListener('mousedown', handlePointerDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [open, saving]);

  const toggleOpen = () => {
    if (saving || disabled) return;
    sessionRef.current += 1;
    if (!open) {
      setSelected(currentIds);
      setQuery('');
    }
    setOpen((v) => !v);
  };

  const toggleProject = (id: string) => {
    setSelected((prev) => (prev.includes(id) ? prev.filter((pid) => pid !== id) : [...prev, id]));
  };

  const filteredProjects = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return projects;
    return projects.filter((p) => `${p.name} ${p.path} ${p.aliases.join(' ')}`.toLowerCase().includes(q));
  }, [projects, query]);

  const hasDanglingRef =
    todo.projectIds.length > currentIds.length || (currentIds.length === 0 && Boolean(todo.projectPath.trim()));
  const dirty =
    hasDanglingRef || selected.length !== currentIds.length || selected.some((id) => !currentIds.includes(id));

  const handleApply = async () => {
    if (saving) return;
    if (!dirty) {
      setOpen(false);
      return;
    }
    const session = sessionRef.current;
    setSaving(true);
    try {
      const ok = await setTodoProjects(todo.id, selected);
      if (ok && session === sessionRef.current) {
        onProjectsReassigned?.();
        setOpen(false);
      }
    } finally {
      setSaving(false);
    }
  };

  const handleOpenProject = async (path: string) => {
    try {
      await rpc('app.openPath', { path });
    } catch (e) {
      toast(String(e), 'error');
    }
  };

  return (
    <div className="proj-picker" ref={rootRef}>
      <div className="proj-picker-pills">
        {linkedProjects.map((p) => (
          <button
            key={p.id}
            type="button"
            className={`proj-pill clickable${open ? ' active' : ''}`}
            disabled={disabled}
            onClick={toggleOpen}
            title={`点击更换关联项目（当前目录：${p.path}）`}
            aria-haspopup="dialog"
            aria-expanded={open}
          >
            <FolderOpen size={11} />
            <span className="proj-pill-label">{p.name}</span>
            <ChevronDown size={10} className="proj-pill-caret" />
          </button>
        ))}
        {linkedProjects.length === 0 && (
          <button
            type="button"
            className={`proj-pill clickable${open ? ' active' : ''}`}
            disabled={disabled}
            onClick={toggleOpen}
            title="点击选择关联项目"
            aria-haspopup="dialog"
            aria-expanded={open}
          >
            <FolderOpen size={11} />
            <span className="proj-pill-label">{todo.projectPath || '未关联项目'}</span>
            <ChevronDown size={10} className="proj-pill-caret" />
          </button>
        )}
        {todo.routingMode === 'manual' && <span className="proj-pill manual">手动指定</span>}
      </div>

      {open &&
        createPortal(
          <div
            ref={popoverRef}
            className="proj-popover"
            role="dialog"
            aria-label="选择关联项目"
            style={{ left: coords.left, top: coords.top }}
          >
            <div className="proj-popover-head">
              <strong>选择关联项目</strong>
            </div>

            {projects.length > 6 && (
              <div className="proj-popover-search">
                <Search size={13} />
                <input
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="搜索项目名、别名或目录..."
                  autoFocus
                />
              </div>
            )}

            <ScrollArea visibility="subtle" viewportClassName="proj-popover-list">
              {filteredProjects.length === 0 ? (
                <div className="proj-popover-empty">
                  {projects.length === 0 ? '请先在「项目」添加项目' : '没有匹配的项目'}
                </div>
              ) : (
                filteredProjects.map((p) => {
                  const checked = selected.includes(p.id);
                  return (
                    <div key={p.id} className={`proj-option${checked ? ' checked' : ''}`}>
                      <button
                        type="button"
                        className="proj-option-select"
                        aria-pressed={checked}
                        onClick={() => toggleProject(p.id)}
                      >
                        <span className={`proj-check${checked ? ' on' : ''}`}>
                          {checked && <Check size={11} strokeWidth={3} />}
                        </span>
                        <span className="proj-option-main">
                          <span className="proj-option-name">{p.name}</span>
                          <span className="proj-option-path mono" title={p.path}>
                            {p.path}
                          </span>
                        </span>
                      </button>
                      <button
                        type="button"
                        className="icon-btn proj-open-btn"
                        title={`打开目录：${p.path}`}
                        aria-label={`打开项目目录 ${p.name}`}
                        onClick={() => void handleOpenProject(p.path)}
                      >
                        <FolderOpen size={13} />
                      </button>
                    </div>
                  );
                })
              )}
            </ScrollArea>

            <div className="proj-popover-foot">
              <span className="proj-popover-hint">
                {selected.length === 0
                  ? canFallbackProjects(settings, projects)
                    ? '不指定项目（按需检索所有项目）'
                    : '不关联项目（纯对话分析）'
                  : `已选 ${selected.length} 个项目`}
              </span>
              <div style={{ display: 'flex', gap: 6 }}>
                <button type="button" className="btn sm ghost" disabled={saving} onClick={() => setOpen(false)}>
                  取消
                </button>
                <button
                  type="button"
                  className="btn sm primary"
                  disabled={saving || !dirty}
                  onClick={() => void handleApply()}
                >
                  {saving ? '应用中...' : '应用选择'}
                </button>
              </div>
            </div>
          </div>,
          document.body,
        )}
    </div>
  );
}
