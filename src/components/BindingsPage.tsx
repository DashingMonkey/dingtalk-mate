import { useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, Link2, Pencil, Plus, Search, Trash2, User, Users, X } from 'lucide-react';
import { useApp } from '../state';
import type { Binding, BindingKind, ConversationInfo } from '../../shared/api';
import { InfoTip } from './InfoTip';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { Toggle } from './Toggle';

type KindFilter = 'all' | BindingKind;

const MAX_VISIBLE_PROJECTS = 3;

function convSource(c: ConversationInfo): string {
  return c.source?.trim() || 'dingtalk:main';
}

function convOptionKey(c: ConversationInfo): string {
  return `${convSource(c)}::${c.cid}`;
}

interface BindingForm {
  id: string | null;
  source: string | null;
  kind: BindingKind;
  targetId: string;
  targetName: string;
  projectIds: string[];
  hint: string;
  enabled: boolean;
}

const EMPTY_BINDING: BindingForm = {
  id: null,
  source: null,
  kind: 'group',
  targetId: '',
  targetName: '',
  projectIds: [],
  hint: '',
  enabled: true,
};

function sortBindings(list: Binding[]): Binding[] {
  return [...list].sort((a, b) => {
    if (a.enabled !== b.enabled) return a.enabled ? -1 : 1;
    return a.targetName.localeCompare(b.targetName, 'zh-CN');
  });
}

export function BindingsPage() {
  const bindings = useApp((s) => s.bindings);
  const projects = useApp((s) => s.projects);
  const conversations = useApp((s) => s.conversations);
  const saveBinding = useApp((s) => s.saveBinding);
  const deleteBinding = useApp((s) => s.deleteBinding);
  const toggleBinding = useApp((s) => s.toggleBinding);
  const toast = useApp((s) => s.toast);

  const [modalOpen, setModalOpen] = useState(false);
  const [form, setForm] = useState<BindingForm>(EMPTY_BINDING);
  const [saving, setSaving] = useState(false);
  const [busyBindingIds, setBusyBindingIds] = useState<Set<string>>(() => new Set());
  const modalSessionRef = useRef(0);

  useEffect(() => {
    if (!modalOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!saving) setModalOpen(false);
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [modalOpen, saving]);
  // 「监听类型 / cid·uid」默认收起，只在找不到会话或需要手动指定时展开
  const [showManual, setShowManual] = useState(false);
  const [query, setQuery] = useState('');
  const [kindFilter, setKindFilter] = useState<KindFilter>('all');
  const [collapsed, setCollapsed] = useState<Record<BindingKind, boolean>>({
    group: false,
    direct: false,
  });

  const projectMap = useMemo(() => new Map(projects.map((p) => [p.id, p])), [projects]);

  const groupCount = useMemo(() => bindings.filter((b) => b.kind === 'group').length, [bindings]);
  const directCount = bindings.length - groupCount;

  const q = query.trim().toLowerCase();

  const { groupBindings, directBindings, totalFiltered } = useMemo(() => {
    const matched = bindings.filter((b) => {
      if (kindFilter !== 'all' && b.kind !== kindFilter) return false;
      if (!q) return true;
      const projNames = b.projectIds.map((pid) => projectMap.get(pid)?.name ?? '').join(' ');
      return `${b.targetName} ${b.targetId} ${b.hint} ${projNames}`.toLowerCase().includes(q);
    });
    const groups = sortBindings(matched.filter((b) => b.kind === 'group'));
    const directs = sortBindings(matched.filter((b) => b.kind === 'direct'));
    return {
      groupBindings: groups,
      directBindings: directs,
      totalFiltered: groups.length + directs.length,
    };
  }, [bindings, kindFilter, q, projectMap]);

  const { groupConversations, directConversations } = useMemo(() => {
    const groups = conversations
      .filter((c) => c.type === 'group')
      .sort((a, b) => a.title.localeCompare(b.title, 'zh-CN'));
    const directs = conversations
      .filter((c) => c.type === 'single')
      .sort((a, b) => a.title.localeCompare(b.title, 'zh-CN'));
    return { groupConversations: groups, directConversations: directs };
  }, [conversations]);

  const openNew = () => {
    modalSessionRef.current += 1;
    setForm(EMPTY_BINDING);
    setShowManual(conversations.length === 0);
    setModalOpen(true);
  };

  const openEdit = (b: Binding) => {
    modalSessionRef.current += 1;
    setForm({
      id: b.id,
      source: b.source ?? null,
      kind: b.kind,
      targetId: b.targetId,
      targetName: b.targetName,
      projectIds: [...b.projectIds],
      hint: b.hint,
      enabled: b.enabled,
    });
    setShowManual(false);
    setModalOpen(true);
  };

  const tryCloseModal = () => {
    if (saving) return;
    setModalOpen(false);
  };

  const toggleProjectInForm = (pid: string) => {
    setForm((prev) => ({
      ...prev,
      projectIds: prev.projectIds.includes(pid)
        ? prev.projectIds.filter((id) => id !== pid)
        : [...prev.projectIds, pid],
    }));
  };

  const removeAutoProject = async (bindingId: string, pid: string) => {
    if (busyBindingIds.has(bindingId)) return;
    const latest = useApp.getState().bindings.find((x) => x.id === bindingId);
    if (!latest) return;
    const remaining = latest.projectIds.filter((id) => id !== pid);
    if (remaining.length === 0) {
      toast('至少保留一个关联项目，如需清空请直接删除该关联规则', 'warning');
      return;
    }
    setBusyBindingIds((prev) => new Set(prev).add(bindingId));
    try {
      await saveBinding({
        id: latest.id,
        source: latest.source ?? null,
        kind: latest.kind,
        targetId: latest.targetId,
        targetName: latest.targetName,
        projectIds: remaining,
        hint: latest.hint,
        enabled: latest.enabled,
      });
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setBusyBindingIds((prev) => {
        const next = new Set(prev);
        next.delete(bindingId);
        return next;
      });
    }
  };

  const pickConversation = (optionKey: string) => {
    const conv = conversations.find((c) => convOptionKey(c) === optionKey);
    if (!conv) return;
    const src = convSource(conv);
    if (conv.type === 'single') {
      setForm((prev) => ({
        ...prev,
        source: src,
        kind: 'direct',
        targetId: conv.otherUid || conv.cid,
        targetName: conv.title,
      }));
    } else {
      setForm((prev) => ({
        ...prev,
        source: src,
        kind: 'group',
        targetId: conv.cid,
        targetName: conv.title,
      }));
    }
  };

  // 把当前表单中的目标会话映射回「已发现会话」下拉选项（空 targetId / 空 otherUid 不参与匹配，并区分多源）
  const trimmedTargetId = form.targetId.trim();
  const pickedConversationKey = trimmedTargetId
    ? (() => {
        const matched = conversations.find(
          (c) =>
            (!form.source || convSource(c) === form.source) &&
            c.type === (form.kind === 'group' ? 'group' : 'single') &&
            (c.cid === trimmedTargetId ||
              (c.type === 'single' && Boolean(c.otherUid.trim()) && c.otherUid === trimmedTargetId)),
        );
        return matched ? convOptionKey(matched) : '';
      })()
    : '';

  const handleSave = async () => {
    if (!form.targetId.trim() || !form.targetName.trim()) {
      toast('请先选择钉钉会话（或手动填写会话 ID）', 'error');
      return;
    }
    if (form.projectIds.length === 0) {
      toast('请至少勾选一个关联项目', 'error');
      return;
    }
    const session = modalSessionRef.current;
    setSaving(true);
    try {
      await saveBinding({
        id: form.id,
        source: form.source,
        kind: form.kind,
        targetId: form.targetId.trim(),
        targetName: form.targetName.trim(),
        projectIds: form.projectIds,
        hint: form.hint.trim(),
        enabled: form.enabled,
      });
      if (session === modalSessionRef.current) setModalOpen(false);
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setSaving(false);
    }
  };

  const toggleGroupCollapsed = (kind: BindingKind) => {
    setCollapsed((prev) => ({ ...prev, [kind]: !prev[kind] }));
  };

  const renderBindingRow = (b: Binding) => {
    const boundProjects = b.projectIds
      .map((pid) => projectMap.get(pid))
      .filter((p): p is NonNullable<typeof p> => Boolean(p));
    const visibleProjects = boundProjects.slice(0, MAX_VISIBLE_PROJECTS);
    const overflowProjects = boundProjects.slice(MAX_VISIBLE_PROJECTS);

    return (
      <div key={b.id} className={`binding-row${b.enabled ? '' : ' disabled'}`}>
        <div className="binding-cell-target">
          <span
            className={`binding-kind-icon ${b.kind === 'group' ? 'is-group' : 'is-direct'}`}
            title={b.kind === 'group' ? '群聊：@我时触发' : '单聊：收到消息即触发'}
          >
            {b.kind === 'group' ? <Users size={13} /> : <User size={13} />}
          </span>
          <span className="binding-name" title={`${b.targetName} (${b.targetId})`}>
            {b.targetName}
          </span>
        </div>

        <div className="binding-cell-projects">
          {visibleProjects.map((p) => {
            const isAuto = b.autoProjectIds.includes(p.id);
            return (
              <span
                key={p.id}
                className={`proj-pill${isAuto ? ' auto' : ''}`}
                title={isAuto ? `${p.name}（复制答案时自动关联，点击 × 移除）` : p.name}
              >
                <span className="binding-pill-label">{p.name}</span>
                {isAuto && (
                  <button
                    type="button"
                    className="proj-pill-remove"
                    title="移除该自动关联"
                    aria-label={`移除自动关联项目 ${p.name}`}
                    disabled={busyBindingIds.has(b.id)}
                    onClick={() => void removeAutoProject(b.id, p.id)}
                  >
                    <X size={10} />
                  </button>
                )}
              </span>
            );
          })}
          {overflowProjects.length > 0 && (
            <button
              type="button"
              className="proj-pill overflow-pill"
              title={`其余关联项目：${overflowProjects.map((p) => p.name).join('、')}`}
              onClick={() => openEdit(b)}
            >
              +{overflowProjects.length}
            </button>
          )}
          {boundProjects.length === 0 && <span className="field-hint">未绑定有效项目</span>}
          {b.hint && (
            <span className="binding-hint-tip">
              <InfoTip text={`专属提示词：${b.hint}`} />
            </span>
          )}
        </div>

        <div className="binding-actions">
          <div className="binding-row-btns">
            <button
              type="button"
              className="win-btn"
              title="编辑关联"
              aria-label={`编辑关联 ${b.targetName}`}
              onClick={() => openEdit(b)}
            >
              <Pencil size={13} />
            </button>
            <button
              type="button"
              className="win-btn close"
              title="删除关联"
              aria-label={`删除关联 ${b.targetName}`}
              onClick={() => {
                if (window.confirm(`确定要删除「${b.targetName}」的关联规则吗？`)) {
                  void deleteBinding(b.id);
                }
              }}
            >
              <Trash2 size={13} />
            </button>
          </div>
          <Toggle checked={b.enabled} onChange={(next) => void toggleBinding(b.id, next)} label="启用该关联" />
        </div>
      </div>
    );
  };

  const renderSection = (kind: BindingKind, label: string, items: Binding[]) => {
    if (items.length === 0) return null;
    const isCollapsed = !q && collapsed[kind];

    if (kindFilter !== 'all') {
      return <div className="binding-card">{items.map(renderBindingRow)}</div>;
    }

    return (
      <section className="binding-group">
        <button
          type="button"
          className={`binding-group-head${isCollapsed ? ' collapsed' : ''}`}
          aria-expanded={!isCollapsed}
          onClick={() => toggleGroupCollapsed(kind)}
        >
          <ChevronDown size={13} className="binding-group-chevron" />
          {kind === 'group' ? <Users size={13} /> : <User size={13} />}
          <span>{label}</span>
          <span className="binding-group-count">{items.length}</span>
        </button>
        {!isCollapsed && <div className="binding-card">{items.map(renderBindingRow)}</div>}
      </section>
    );
  };

  return (
    <ScrollArea layout="fill" viewportClassName="page-scroll">
      <div className="page-inner">
        <div className="page-header">
          <h1 className="page-title">会话关联</h1>
          <button type="button" className="btn primary" onClick={openNew}>
            <Plus size={15} />
            新增关联
          </button>
        </div>

        {bindings.length === 0 ? (
          <div className="settings-section">
            <div className="empty-state">
              <Link2 size={32} />
              <h3>尚未配置会话关联</h3>
              <button type="button" className="btn primary" onClick={openNew}>
                <Plus size={14} />
                创建第一条会话关联
              </button>
            </div>
          </div>
        ) : (
          <>
            <div className="binding-toolbar">
              <div className="search-box">
                <Search size={14} />
                <input
                  className="input"
                  value={query}
                  onChange={(e) => setQuery(e.target.value)}
                  placeholder="搜索会话、项目、提示词..."
                />
              </div>
              <Segmented<KindFilter>
                value={kindFilter}
                onChange={setKindFilter}
                options={[
                  { value: 'all', label: '全部', count: bindings.length },
                  { value: 'group', label: '群聊', count: groupCount },
                  { value: 'direct', label: '单聊', count: directCount },
                ]}
              />
            </div>

            {totalFiltered === 0 ? (
              <div className="settings-section">
                <div className="empty-state" style={{ padding: '24px 16px' }}>
                  <Search size={24} />
                  <h3>没有匹配的结果</h3>
                </div>
              </div>
            ) : (
              <div className="binding-groups">
                {renderSection('group', '群聊', groupBindings)}
                {renderSection('direct', '单聊', directBindings)}
              </div>
            )}
          </>
        )}
      </div>

      {modalOpen && (
        <div className="modal-backdrop" onMouseDown={tryCloseModal}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label={form.id ? '编辑会话关联' : '新增会话关联'}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="modal-head">
              <h3>{form.id ? '编辑会话关联' : '新增会话关联'}</h3>
              <button
                type="button"
                className="win-btn"
                aria-label="关闭关联弹窗"
                disabled={saving}
                onClick={tryCloseModal}
              >
                <X size={15} />
              </button>
            </div>

            <ScrollArea layout="grow" viewportClassName="modal-body">
              {conversations.length > 0 && (
                <div className="form-field">
                  <label className="field-label">选择会话</label>
                  <select
                    className="select"
                    value={pickedConversationKey}
                    onChange={(e) => {
                      if (e.target.value) pickConversation(e.target.value);
                    }}
                  >
                    <option value="">选择会话...</option>
                    {groupConversations.length > 0 && (
                      <optgroup label="群聊">
                        {groupConversations.map((c) => {
                          const key = convOptionKey(c);
                          return (
                            <option key={key} value={key}>
                              {c.title}
                            </option>
                          );
                        })}
                      </optgroup>
                    )}
                    {directConversations.length > 0 && (
                      <optgroup label="单聊">
                        {directConversations.map((c) => {
                          const key = convOptionKey(c);
                          return (
                            <option key={key} value={key}>
                              {c.title}
                            </option>
                          );
                        })}
                      </optgroup>
                    )}
                  </select>
                </div>
              )}

              <div className="form-field">
                <label className="field-label">会话名称 *</label>
                <input
                  className="input"
                  value={form.targetName}
                  onChange={(e) => setForm({ ...form, targetName: e.target.value })}
                  placeholder="例如：华东实施交付支持群"
                />
              </div>

              <div className="form-field">
                <label className="field-label">
                  目标会话
                  <button type="button" className="link-btn" onClick={() => setShowManual((v) => !v)}>
                    {showManual ? '收起手动填写' : '手动填写会话 ID'}
                  </button>
                </label>
                {showManual ? (
                  <div className="form-grid">
                    <div className="form-field">
                      <label className="field-label">监听类型</label>
                      <select
                        className="select"
                        value={form.kind}
                        onChange={(e) => {
                          const nextKind = e.target.value as BindingKind;
                          setForm((prev) => ({
                            ...prev,
                            kind: nextKind,
                            targetId: prev.kind === nextKind ? prev.targetId : '',
                          }));
                        }}
                      >
                        <option value="group">群聊（@我时触发）</option>
                        <option value="direct">单聊联系人（发消息即触发）</option>
                      </select>
                    </div>
                    <div className="form-field">
                      <label className="field-label">{form.kind === 'group' ? '钉钉群 cid *' : '联系人 uid *'}</label>
                      <input
                        className="input mono"
                        value={form.targetId}
                        onChange={(e) => setForm({ ...form, targetId: e.target.value })}
                        placeholder={form.kind === 'group' ? '例如：cid_impl_north' : '例如：20002'}
                      />
                    </div>
                  </div>
                ) : (
                  <div className="binding-target-summary">
                    {form.targetId.trim() ? (
                      <>
                        <span className="proj-pill">{form.kind === 'group' ? '群聊' : '单聊'}</span>
                        <span>{form.targetName.trim() || '未命名会话'}</span>
                        <span className="field-hint mono">{form.targetId}</span>
                      </>
                    ) : (
                      <span className="field-hint">未选择会话</span>
                    )}
                  </div>
                )}
              </div>

              <div className="form-field">
                <label className="field-label">关联项目 *</label>
                {projects.length === 0 ? (
                  <div className="field-hint">请先在「项目资产库」添加项目</div>
                ) : (
                  <div className="project-check-grid">
                    {projects.map((p) => {
                      const checked = form.projectIds.includes(p.id);
                      return (
                        <label key={p.id} className={`project-check${checked ? ' checked' : ''}`}>
                          <input type="checkbox" checked={checked} onChange={() => toggleProjectInForm(p.id)} />
                          <div>
                            <div style={{ fontWeight: 600, fontSize: 12.5 }}>{p.name}</div>
                            <div className="field-hint">{p.aliases.slice(0, 3).join(' · ') || p.path}</div>
                          </div>
                        </label>
                      );
                    })}
                  </div>
                )}
              </div>

              <div className="form-field">
                <label className="field-label">专属提示词</label>
                <textarea
                  className="textarea"
                  rows={2}
                  value={form.hint}
                  onChange={(e) => setForm({ ...form, hint: e.target.value })}
                  placeholder="例如：优先排查 release/2.8 分支的华东仓配置"
                />
              </div>
            </ScrollArea>

            <div className="modal-foot">
              <button type="button" className="btn" disabled={saving} onClick={tryCloseModal}>
                取消
              </button>
              <button type="button" className="btn primary" disabled={saving} onClick={() => void handleSave()}>
                {saving ? '保存中...' : '保存关联'}
              </button>
            </div>
          </div>
        </div>
      )}
    </ScrollArea>
  );
}
