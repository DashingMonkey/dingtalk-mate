import { useEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, Link2, Pencil, Plus, RefreshCw, Search, Trash2, User, Users, X } from 'lucide-react';
import { canFallbackProjects } from '../lib';
import { useApp } from '../state';
import type { Binding, BindingKind, BindingSaveInput, ConversationInfo, GroupTriggerMode } from '../../shared/api';
import { ConversationPickerModal, conversationOptionKey, conversationSource } from './ConversationPickerModal';
import { confirmDialog } from './ConfirmDialog';
import { InfoTip } from './InfoTip';
import { ProjectFormModal } from './ProjectFormModal';
import { ScrollArea } from './ScrollArea';
import { Segmented } from './Segmented';
import { Select } from './Select';
import { Toggle } from './Toggle';

type KindFilter = 'all' | BindingKind;
type PickerMode = 'new' | 'repick' | 'rebatch';

const MAX_VISIBLE_PROJECTS = 3;

interface SelectedTarget {
  source: string | null;
  kind: BindingKind;
  /** 保留原始会话 cid，确保单聊在 cid !== otherUid（如 10001:20002 vs 20002）下与选择器「已关联」判定完全一致 */
  cid?: string;
  targetId: string;
  targetName: string;
  memberCount?: number;
  nickName?: string;
}

interface BindingForm {
  id: string | null;
  /** 仅批量新建或从选择器带入展示元数据（memberCount/nickName）时使用；单目标提交以 kind/targetId/targetName 为唯一真相源 */
  targets: SelectedTarget[];
  source: string | null;
  kind: BindingKind;
  targetId: string;
  targetName: string;
  projectIds: string[];
  triggerMode: GroupTriggerMode;
  triggerModeTouched: boolean;
  hint: string;
  enabled: boolean;
}

const EMPTY_BINDING: BindingForm = {
  id: null,
  targets: [],
  source: null,
  kind: 'group',
  targetId: '',
  targetName: '',
  projectIds: [],
  triggerMode: 'mention',
  triggerModeTouched: false,
  hint: '',
  enabled: true,
};

function sortBindings(list: Binding[]): Binding[] {
  return [...list].sort((a, b) => {
    if (a.enabled !== b.enabled) return a.enabled ? -1 : 1;
    return a.targetName.localeCompare(b.targetName, 'zh-CN');
  });
}

function conversationToTarget(c: ConversationInfo): SelectedTarget {
  const src = conversationSource(c);
  if (c.type === 'single') {
    return {
      source: src,
      kind: 'direct',
      cid: c.cid,
      targetId: c.otherUid || c.cid,
      targetName: c.title,
      nickName: c.nickName,
    };
  }
  return {
    source: src,
    kind: 'group',
    cid: c.cid,
    targetId: c.cid,
    targetName: c.title,
    memberCount: c.memberCount,
  };
}

function findConversationForBinding(b: Binding, conversations: ConversationInfo[]): ConversationInfo | null {
  const bSource = b.source?.trim() || 'dingtalk:main';
  const expectedType = b.kind === 'group' ? 'group' : 'single';
  const tid = b.targetId.trim();
  if (!tid) return null;
  return (
    conversations.find(
      (c) =>
        conversationSource(c) === bSource &&
        c.type === expectedType &&
        (c.cid === tid || (c.type === 'single' && Boolean(c.otherUid.trim()) && c.otherUid === tid)),
    ) ?? null
  );
}

function findExistingBindingForTarget(t: SelectedTarget, list: Binding[]): Binding | undefined {
  const src = t.source?.trim() || 'dingtalk:main';
  const tid = t.targetId.trim();
  const rawCid = t.cid?.trim() || '';
  return list.find((b) => {
    if ((b.source?.trim() || 'dingtalk:main') !== src || b.kind !== t.kind) return false;
    const bTid = b.targetId.trim();
    if (!bTid) return false;
    return bTid === tid || (Boolean(rawCid) && bTid === rawCid);
  });
}

export function BindingsPage() {
  const settings = useApp((s) => s.settings);
  const bindings = useApp((s) => s.bindings);
  const projects = useApp((s) => s.projects);
  const conversations = useApp((s) => s.conversations);
  const refreshingSource = useApp((s) => s.refreshingSource);
  const refreshSource = useApp((s) => s.refreshSource);
  const saveSettings = useApp((s) => s.saveSettings);
  const saveBinding = useApp((s) => s.saveBinding);
  const saveBindingsBatch = useApp((s) => s.saveBindingsBatch);
  const deleteBinding = useApp((s) => s.deleteBinding);
  const toggleBinding = useApp((s) => s.toggleBinding);
  const toast = useApp((s) => s.toast);
  const allowFallbackProjects = canFallbackProjects(settings, projects);

  // 独立会话选择弹窗状态
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerKind, setPickerKind] = useState<BindingKind>('group');
  const [pickerMode, setPickerMode] = useState<PickerMode>('new');
  const [pickerInitialKeys, setPickerInitialKeys] = useState<string[] | undefined>(undefined);

  // 关联项目配置弹窗状态
  const [modalOpen, setModalOpen] = useState(false);
  const [projectModalOpen, setProjectModalOpen] = useState(false);
  const [form, setForm] = useState<BindingForm>(EMPTY_BINDING);
  const [saving, setSaving] = useState(false);
  const [busyBindingIds, setBusyBindingIds] = useState<Set<string>>(() => new Set());
  const confirmingDeleteRef = useRef<Set<string>>(new Set());
  const addProjectBtnRef = useRef<HTMLButtonElement>(null);
  const modalSessionRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 「手动填写会话 ID」仅在找不到会话或手动兜底时展开
  const [showManual, setShowManual] = useState(false);
  const [query, setQuery] = useState('');
  const [kindFilter, setKindFilter] = useState<KindFilter>('all');
  const [collapsed, setCollapsed] = useState<Record<BindingKind, boolean>>({
    group: false,
    direct: false,
  });

  useEffect(() => {
    if (!modalOpen || pickerOpen || projectModalOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!saving) setModalOpen(false);
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [modalOpen, pickerOpen, projectModalOpen, saving]);

  const projectMap = useMemo(() => new Map(projects.map((p) => [p.id, p])), [projects]);

  const groupCount = useMemo(() => bindings.filter((b) => b.kind === 'group').length, [bindings]);
  const directCount = bindings.length - groupCount;
  const enabledCount = useMemo(() => bindings.filter((b) => b.enabled).length, [bindings]);

  const q = query.trim().toLowerCase();

  const { groupBindings, directBindings, totalFiltered } = useMemo(() => {
    const matched = bindings.filter((b) => {
      if (kindFilter !== 'all' && b.kind !== kindFilter) return false;
      if (!q) return true;
      const projNames = b.projectIds.map((pid) => projectMap.get(pid)?.name ?? '').join(' ');
      const triggerText = b.kind === 'group' && b.triggerMode === 'all' ? '全消息 全部消息' : '';
      return `${b.targetName} ${b.targetId} ${b.hint} ${projNames} ${triggerText}`.toLowerCase().includes(q);
    });
    const groups = sortBindings(matched.filter((b) => b.kind === 'group'));
    const directs = sortBindings(matched.filter((b) => b.kind === 'direct'));
    return {
      groupBindings: groups,
      directBindings: directs,
      totalFiltered: groups.length + directs.length,
    };
  }, [bindings, kindFilter, q, projectMap]);

  const openManualForm = (defaultKind: BindingKind) => {
    modalSessionRef.current += 1;
    setForm({
      ...EMPTY_BINDING,
      kind: defaultKind,
    });
    setShowManual(true);
    setModalOpen(true);
  };

  const openNewWithPicker = async (defaultKind: BindingKind) => {
    if (conversations.length === 0) {
      const session = modalSessionRef.current;
      const status = await refreshSource({ silent: true });
      if (status === 'busy' || !mountedRef.current || session !== modalSessionRef.current) return;
      if (status === 'error') {
        openManualForm(defaultKind);
        return;
      }
      if (useApp.getState().conversations.length === 0) {
        toast('未读取到钉钉会话，可手动填写会话 ID', 'info');
        openManualForm(defaultKind);
        return;
      }
    }
    setPickerMode('new');
    setPickerKind(defaultKind);
    setPickerInitialKeys(undefined);
    setPickerOpen(true);
  };

  const openRepick = (defaultKind: BindingKind) => {
    if (saving) return;
    setPickerMode('repick');
    setPickerKind(defaultKind);
    setPickerInitialKeys(undefined);
    setPickerOpen(true);
  };

  const openRebatch = () => {
    if (saving) return;
    const keys: string[] = [];
    for (const t of form.targets) {
      const src = t.source?.trim() || 'dingtalk:main';
      const cid = t.cid || t.targetId;
      const matched = conversations.find(
        (c) =>
          conversationSource(c) === src &&
          c.type === (t.kind === 'group' ? 'group' : 'single') &&
          (c.cid === cid || (c.type === 'single' && c.otherUid === t.targetId)),
      );
      if (matched) keys.push(conversationOptionKey(matched));
    }
    setPickerMode('rebatch');
    setPickerKind(form.targets[0]?.kind ?? 'group');
    setPickerInitialKeys(keys);
    setPickerOpen(true);
  };

  const openEdit = (b: Binding) => {
    modalSessionRef.current += 1;
    const conv = findConversationForBinding(b, conversations);
    const target: SelectedTarget = {
      source: b.source ?? null,
      kind: b.kind,
      cid: conv?.cid,
      targetId: b.targetId,
      targetName: b.targetName,
      memberCount: conv?.type === 'group' ? conv.memberCount : undefined,
      nickName: conv?.type === 'single' ? conv.nickName : undefined,
    };
    setForm({
      id: b.id,
      targets: [target],
      source: b.source ?? null,
      kind: b.kind,
      targetId: b.targetId,
      targetName: b.targetName,
      projectIds: [...b.projectIds],
      triggerMode: b.kind === 'group' && b.triggerMode === 'all' ? 'all' : 'mention',
      triggerModeTouched: false,
      hint: b.hint,
      enabled: b.enabled,
    });
    setShowManual(false);
    setModalOpen(true);
  };

  const handlePickerConfirm = (selected: ConversationInfo[]) => {
    setPickerOpen(false);
    if (selected.length === 0) return;

    const mapped = selected.map(conversationToTarget);
    if (pickerMode === 'repick') {
      const first = mapped[0];
      if (form.id) {
        const conflict = findExistingBindingForTarget(first, bindings);
        if (conflict && conflict.id !== form.id) {
          toast(`「${conflict.targetName || first.targetName}」已存在会话关联，如需调整请直接编辑原关联`, 'warning');
          return;
        }
      }
      const existingForRepick = findExistingBindingForTarget(first, bindings);
      setForm((prev) => ({
        ...prev,
        targets: [first],
        source: first.source,
        kind: first.kind,
        targetId: first.targetId,
        targetName: first.targetName,
        triggerMode:
          first.kind !== 'group'
            ? 'mention'
            : prev.triggerModeTouched
              ? prev.triggerMode
              : existingForRepick && existingForRepick.kind === 'group'
                ? existingForRepick.triggerMode
                : 'mention',
      }));
      setShowManual(false);
      return;
    }

    if (pickerMode === 'rebatch') {
      const first = mapped[0];
      const existingSingle = mapped.length === 1 ? findExistingBindingForTarget(first, bindings) : undefined;
      setForm((prev) => ({
        ...prev,
        id: existingSingle?.id ?? null,
        targets: mapped,
        source: first.source,
        kind: first.kind,
        targetId: existingSingle?.targetId ?? first.targetId,
        targetName: existingSingle?.targetName ?? first.targetName,
        triggerMode:
          !prev.triggerModeTouched && existingSingle && existingSingle.kind === 'group'
            ? existingSingle.triggerMode
            : prev.triggerMode,
      }));
      setShowManual(false);
      return;
    }

    modalSessionRef.current += 1;
    const first = mapped[0];
    const existing = mapped.length === 1 ? findExistingBindingForTarget(first, bindings) : undefined;

    setForm({
      id: existing?.id ?? null,
      targets: mapped,
      source: existing?.source ?? first.source,
      kind: first.kind,
      targetId: existing?.targetId ?? first.targetId,
      targetName: existing?.targetName ?? first.targetName,
      projectIds: existing ? [...existing.projectIds] : [],
      triggerMode: existing && existing.kind === 'group' && existing.triggerMode === 'all' ? 'all' : 'mention',
      triggerModeTouched: false,
      hint: existing?.hint ?? '',
      enabled: existing?.enabled ?? true,
    });
    setShowManual(false);
    setModalOpen(true);
  };

  const tryCloseModal = () => {
    if (saving || projectModalOpen) return;
    setModalOpen(false);
  };

  const closeProjectModal = () => {
    setProjectModalOpen(false);
    window.requestAnimationFrame(() => {
      if (mountedRef.current) addProjectBtnRef.current?.focus();
    });
  };

  const toggleProjectInForm = (pid: string) => {
    setForm((prev) => ({
      ...prev,
      projectIds: prev.projectIds.includes(pid)
        ? prev.projectIds.filter((id) => id !== pid)
        : [...prev.projectIds, pid],
    }));
  };

  const removeBatchTarget = (targetKey: string) => {
    if (saving) return;
    setForm((prev) => {
      const remaining = prev.targets.filter(
        (t) => `${t.source ?? 'dingtalk:main'}::${t.kind}::${t.cid ?? t.targetId}` !== targetKey,
      );
      if (remaining.length === 0) return prev;
      const first = remaining[0];
      const existingSingle = remaining.length === 1 ? findExistingBindingForTarget(first, bindings) : undefined;
      return {
        ...prev,
        id: existingSingle?.id ?? null,
        targets: remaining,
        source: existingSingle?.source ?? first.source,
        kind: first.kind,
        targetId: existingSingle?.targetId ?? first.targetId,
        targetName: existingSingle?.targetName ?? first.targetName,
        triggerMode:
          !prev.triggerModeTouched && existingSingle && existingSingle.kind === 'group'
            ? existingSingle.triggerMode
            : prev.triggerMode,
      };
    });
  };

  const removeAutoProject = async (bindingId: string, pid: string) => {
    if (busyBindingIds.has(bindingId)) return;
    const latest = useApp.getState().bindings.find((x) => x.id === bindingId);
    if (!latest) return;
    const remaining = latest.projectIds.filter((id) => id !== pid);
    setBusyBindingIds((prev) => new Set(prev).add(bindingId));
    try {
      await saveBinding({
        id: latest.id,
        source: latest.source ?? null,
        kind: latest.kind,
        targetId: latest.targetId,
        targetName: latest.targetName,
        projectIds: remaining,
        triggerMode: latest.triggerMode,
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

  const handleDeleteBinding = async (binding: Binding) => {
    if (busyBindingIds.has(binding.id) || confirmingDeleteRef.current.has(binding.id)) return;
    confirmingDeleteRef.current.add(binding.id);
    let confirmed = false;
    try {
      confirmed = await confirmDialog({
        title: '删除会话关联',
        message: `确定要删除「${binding.targetName}」的会话关联吗？`,
        confirmLabel: '删除',
        tone: 'danger',
      });
    } finally {
      confirmingDeleteRef.current.delete(binding.id);
    }
    if (!confirmed) return;
    setBusyBindingIds((prev) => new Set(prev).add(binding.id));
    try {
      await deleteBinding(binding.id);
    } finally {
      setBusyBindingIds((prev) => {
        const next = new Set(prev);
        next.delete(binding.id);
        return next;
      });
    }
  };

  const isBatchForm = !form.id && !showManual && form.targets.length > 1;

  const batchMergeCount = useMemo(() => {
    if (!isBatchForm) return 0;
    return form.targets.filter((t) => Boolean(findExistingBindingForTarget(t, bindings))).length;
  }, [isBatchForm, form.targets, bindings]);

  const singleTargetMeta = useMemo(() => {
    const trimmedId = form.targetId.trim();
    if (!trimmedId) return null;
    const t0 = form.targets[0];
    if (t0 && t0.kind === form.kind && t0.targetId.trim() === trimmedId) {
      return { memberCount: t0.memberCount, nickName: t0.nickName };
    }
    const conv = conversations.find(
      (c) =>
        (!form.source || conversationSource(c) === form.source) &&
        c.type === (form.kind === 'group' ? 'group' : 'single') &&
        (c.cid === trimmedId || (c.type === 'single' && Boolean(c.otherUid.trim()) && c.otherUid === trimmedId)),
    );
    return conv
      ? {
          memberCount: conv.type === 'group' ? conv.memberCount : undefined,
          nickName: conv.type === 'single' ? conv.nickName : undefined,
        }
      : { memberCount: undefined, nickName: undefined };
  }, [form.kind, form.source, form.targetId, form.targets, conversations]);

  const handleSave = async () => {
    if (saving || pickerOpen || projectModalOpen) return;
    const session = modalSessionRef.current;

    if (isBatchForm) {
      setSaving(true);
      try {
        const latestBindings = useApp.getState().bindings;
        const trimmedHint = form.hint.trim();
        const inputs: BindingSaveInput[] = form.targets.map((t) => {
          const existing = findExistingBindingForTarget(t, latestBindings);
          return {
            id: existing?.id ?? null,
            source: existing?.source ?? t.source,
            kind: t.kind,
            targetId: existing?.targetId ?? t.targetId.trim(),
            targetName: existing?.targetName || t.targetName.trim(),
            projectIds: existing
              ? Array.from(new Set([...existing.projectIds, ...form.projectIds]))
              : [...form.projectIds],
            triggerMode:
              t.kind === 'group'
                ? existing && !form.triggerModeTouched
                  ? existing.triggerMode
                  : form.triggerMode
                : 'mention',
            hint: trimmedHint || existing?.hint || '',
            enabled: existing?.enabled ?? true,
          };
        });
        const res = await saveBindingsBatch(inputs);
        if (session !== modalSessionRef.current) return;
        if (res.failed.length === 0) {
          setModalOpen(false);
        } else {
          const failedIds = new Set(res.failed.map((f) => f.targetId));
          setForm((prev) => {
            const remaining = prev.targets.filter((t) => {
              const existing = findExistingBindingForTarget(t, latestBindings);
              const effectiveId = existing?.targetId ?? t.targetId.trim();
              return failedIds.has(effectiveId);
            });
            if (remaining.length === 0) return prev;
            const first = remaining[0];
            return {
              ...prev,
              targets: remaining,
              source: first.source,
              kind: first.kind,
              targetId: first.targetId,
              targetName: first.targetName,
            };
          });
        }
      } finally {
        setSaving(false);
      }
      return;
    }

    if (!form.targetId.trim() || !form.targetName.trim()) {
      toast('请先选择钉钉会话（或手动填写会话 ID）', 'error');
      return;
    }
    setSaving(true);
    try {
      await saveBinding({
        id: form.id,
        source: form.source,
        kind: form.kind,
        targetId: form.targetId.trim(),
        targetName: form.targetName.trim(),
        projectIds: form.projectIds,
        triggerMode: form.kind === 'group' ? form.triggerMode : 'mention',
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
            title={
              b.kind === 'group'
                ? b.triggerMode === 'all'
                  ? '群聊：群内所有消息触发'
                  : '群聊：仅 @我 时触发'
                : '单聊：收到消息即触发'
            }
          >
            {b.kind === 'group' ? <Users size={13} /> : <User size={13} />}
          </span>
          <span className="binding-name" title={b.targetName}>
            {b.targetName}
          </span>
          {b.kind === 'group' && b.triggerMode === 'all' && (
            <span className="binding-trigger-pill" title="群内所有消息均触发任务识别（不含明确 @他人）">
              全消息
            </span>
          )}
        </div>

        <div className="binding-cell-projects">
          {visibleProjects.map((p) => {
            const isAuto = b.autoProjectIds.includes(p.id);
            return (
              <span
                key={p.id}
                className={`proj-pill${isAuto ? ' auto' : ''}`}
                title={isAuto ? `${p.name}（复制答案时快捷添加，点击 × 移除）` : p.name}
              >
                <span className="binding-pill-label">{p.name}</span>
                {isAuto && (
                  <button
                    type="button"
                    className="proj-pill-remove"
                    title="移除该快捷关联"
                    aria-label={`移除快捷关联项目 ${p.name}`}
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
          {boundProjects.length === 0 && (
            <span className="field-hint">
              {b.projectIds.length === 0
                ? allowFallbackProjects
                  ? '按需检索所有项目'
                  : '仅对话分析'
                : '未绑定有效项目'}
            </span>
          )}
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
              disabled={busyBindingIds.has(b.id)}
              onClick={() => void handleDeleteBinding(b)}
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

  const singleNick = form.kind === 'direct' ? (singleTargetMeta?.nickName ?? '').trim() : '';
  const showSingleNick = Boolean(singleNick && singleNick !== form.targetName.trim());
  const hasGroupInForm = isBatchForm ? form.targets.some((t) => t.kind === 'group') : form.kind === 'group';
  const hasMixedKindsInBatch = isBatchForm && hasGroupInForm && form.targets.some((t) => t.kind === 'direct');
  const isWhitelistMode = !settings.autoRecognizeUnbound;
  const isWhitelistEmpty = isWhitelistMode && enabledCount === 0;

  return (
    <>
      <ScrollArea layout="fill" viewportClassName="page-scroll">
        <div className="page-inner">
          <div className="page-header">
            <h1 className="page-title">会话</h1>
            <div className="binding-header-actions">
              <button
                type="button"
                className="btn primary"
                disabled={refreshingSource}
                onClick={() => void openNewWithPicker('group')}
              >
                <Users size={14} />
                新增群聊关联
              </button>
              <button
                type="button"
                className="btn"
                disabled={refreshingSource}
                onClick={() => void openNewWithPicker('direct')}
              >
                <User size={14} />
                新增单聊关联
              </button>
            </div>
          </div>

          <div className={`policy-bar${isWhitelistMode ? ' is-strict' : ''}`}>
            <div className="policy-bar-left">
              <span className="policy-bar-title">仅监听已关联会话</span>
              <span className="policy-bar-sub">
                {!isWhitelistMode
                  ? '未配置或未启用的会话按默认规则触发（群聊 @我 · 单聊全部）'
                  : isWhitelistEmpty
                    ? '当前没有已启用的关联会话，将不会识别新任务，请在下方新增或开启会话'
                    : `仅监听下方 ${enabledCount} 个已启用的会话，其余会话不再新建任务`}
              </span>
            </div>
            <div className="policy-bar-right">
              <Toggle
                checked={isWhitelistMode}
                onChange={(v) => void saveSettings({ autoRecognizeUnbound: !v })}
                label="仅监听已关联会话"
              />
            </div>
          </div>

          {bindings.length === 0 ? (
            <div className="settings-section">
              <div className="empty-state">
                <Link2 size={32} />
                <h3>尚未配置会话关联</h3>
                {conversations.length === 0 ? (
                  <>
                    <div className="binding-header-actions">
                      <button
                        type="button"
                        className="btn primary"
                        disabled={refreshingSource}
                        onClick={() => void refreshSource()}
                      >
                        <RefreshCw size={14} className={refreshingSource ? 'spin' : ''} />
                        {refreshingSource ? '同步中...' : '同步钉钉会话列表'}
                      </button>
                    </div>
                    <button
                      type="button"
                      className="link-btn"
                      disabled={refreshingSource}
                      onClick={() => openManualForm('group')}
                    >
                      或手动填写会话 ID
                    </button>
                  </>
                ) : (
                  <div className="binding-header-actions">
                    <button type="button" className="btn primary" onClick={() => void openNewWithPicker('group')}>
                      <Users size={14} />
                      新增群聊关联
                    </button>
                    <button type="button" className="btn" onClick={() => void openNewWithPicker('direct')}>
                      <User size={14} />
                      新增单聊关联
                    </button>
                  </div>
                )}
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
      </ScrollArea>

      {/* 弹窗置于外层 ScrollArea 之外，避免虚拟列表高频渲染触发页面滚动容器 MutationObserver */}
      <ConversationPickerModal
        open={pickerOpen}
        initialKind={pickerKind}
        conversations={conversations}
        bindings={bindings}
        projects={projects}
        allowBatch={pickerMode !== 'repick'}
        initialBatchMode={pickerMode === 'rebatch'}
        initialSelectedKeys={pickerMode === 'rebatch' ? pickerInitialKeys : undefined}
        confirmLabel={
          pickerMode === 'repick' ? '确认更换' : pickerMode === 'rebatch' ? '确认更新已选' : '下一步：配置关联'
        }
        onClose={() => setPickerOpen(false)}
        onConfirm={handlePickerConfirm}
        onManualFallback={(fallbackKind) => {
          setPickerOpen(false);
          if (pickerMode === 'repick' || pickerMode === 'rebatch') {
            setForm((prev) => ({
              ...prev,
              targets: [],
              kind: fallbackKind,
              targetId: prev.kind === fallbackKind && prev.targets.length <= 1 ? prev.targetId : '',
              targetName: prev.targets.length <= 1 ? prev.targetName : '',
            }));
            setShowManual(true);
          } else {
            openManualForm(fallbackKind);
          }
        }}
      />

      {modalOpen && (
        <div className="modal-backdrop align-top" inert={pickerOpen || projectModalOpen} onMouseDown={tryCloseModal}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label={form.id ? '编辑会话关联' : isBatchForm ? '批量新增会话关联' : '新增会话关联'}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="modal-head">
              <h3>
                {form.id
                  ? '编辑会话关联'
                  : isBatchForm
                    ? `批量新增会话关联（${form.targets.length} 个）`
                    : '新增会话关联'}
              </h3>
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
              <div className="form-field">
                <div className="binding-target-head">
                  <label className="field-label" style={{ margin: 0 }}>
                    {isBatchForm ? `已选会话 (${form.targets.length})` : '已选会话'}
                  </label>
                  <div className="binding-target-tools">
                    {isBatchForm ? (
                      conversations.length > 0 && (
                        <button type="button" className="btn sm" disabled={saving} onClick={openRebatch}>
                          调整已选会话
                        </button>
                      )
                    ) : (
                      <>
                        {conversations.length > 0 && (
                          <>
                            <button
                              type="button"
                              className="btn sm"
                              disabled={saving}
                              onClick={() => openRepick('group')}
                            >
                              重选群聊
                            </button>
                            <button
                              type="button"
                              className="btn sm"
                              disabled={saving}
                              onClick={() => openRepick('direct')}
                            >
                              重选单聊
                            </button>
                          </>
                        )}
                        <button
                          type="button"
                          className="link-btn"
                          disabled={saving}
                          onClick={() => setShowManual((v) => !v)}
                        >
                          {showManual ? '收起手动填写' : '手动填写 ID'}
                        </button>
                      </>
                    )}
                  </div>
                </div>

                {showManual ? (
                  <div className="form-grid" style={{ marginTop: 6 }}>
                    <div className="form-field">
                      <label className="field-label">监听类型</label>
                      <Select
                        variant="block"
                        ariaLabel="监听类型"
                        disabled={saving}
                        value={form.kind}
                        onChange={(v) => {
                          const nextKind = v as BindingKind;
                          setForm((prev) => ({
                            ...prev,
                            targets: [],
                            kind: nextKind,
                            targetId: prev.kind === nextKind ? prev.targetId : '',
                          }));
                        }}
                        options={[
                          { value: 'group', label: '群聊' },
                          { value: 'direct', label: '单聊联系人' },
                        ]}
                      />
                    </div>
                    <div className="form-field">
                      <label className="field-label">{form.kind === 'group' ? '钉钉群 cid *' : '联系人 uid *'}</label>
                      <input
                        className="input mono"
                        disabled={saving}
                        value={form.targetId}
                        onChange={(e) => setForm((prev) => ({ ...prev, targets: [], targetId: e.target.value }))}
                        placeholder={form.kind === 'group' ? '例如：cid_impl_north' : '例如：20002'}
                      />
                    </div>
                  </div>
                ) : (
                  <div className="binding-selected-box">
                    {isBatchForm ? (
                      <div className="binding-selected-list">
                        {form.targets.map((t) => {
                          const pillKey = `${t.source ?? 'dingtalk:main'}::${t.kind}::${t.cid ?? t.targetId}`;
                          const cleanNick = t.kind === 'direct' ? (t.nickName ?? '').trim() : '';
                          const showNick = Boolean(cleanNick && cleanNick !== t.targetName.trim());
                          const willMerge = Boolean(findExistingBindingForTarget(t, bindings));
                          return (
                            <span key={pillKey} className="binding-selected-pill">
                              <span
                                className={`binding-kind-icon binding-selected-icon ${
                                  t.kind === 'group' ? 'is-group' : 'is-direct'
                                }`}
                              >
                                {t.kind === 'group' ? <Users size={11} /> : <User size={11} />}
                              </span>
                              <span className="binding-selected-name">{t.targetName}</span>
                              {t.kind === 'group' && Boolean(t.memberCount && t.memberCount > 0) && (
                                <span className="binding-selected-meta">{t.memberCount}人</span>
                              )}
                              {showNick && <span className="binding-selected-meta">{cleanNick}</span>}
                              {willMerge && (
                                <span className="binding-selected-merge" title="该会话已有关联，保存时将合并关联项目">
                                  将合并
                                </span>
                              )}
                              <button
                                type="button"
                                className="binding-selected-remove"
                                aria-label={`移除 ${t.targetName}`}
                                disabled={saving}
                                onClick={() => removeBatchTarget(pillKey)}
                              >
                                <X size={11} />
                              </button>
                            </span>
                          );
                        })}
                      </div>
                    ) : form.targetId.trim() ? (
                      <div className="binding-selected-list">
                        <span className="binding-selected-pill">
                          <span
                            className={`binding-kind-icon binding-selected-icon ${
                              form.kind === 'group' ? 'is-group' : 'is-direct'
                            }`}
                          >
                            {form.kind === 'group' ? <Users size={11} /> : <User size={11} />}
                          </span>
                          <span className="binding-selected-name">{form.targetName.trim() || '未命名会话'}</span>
                          {form.kind === 'group' &&
                            Boolean(singleTargetMeta?.memberCount && singleTargetMeta.memberCount > 0) && (
                              <span className="binding-selected-meta">{singleTargetMeta?.memberCount}人</span>
                            )}
                          {showSingleNick && <span className="binding-selected-meta">{singleNick}</span>}
                        </span>
                      </div>
                    ) : (
                      <span className="field-hint">尚未选择会话</span>
                    )}
                  </div>
                )}
              </div>

              {!isBatchForm && (
                <div className="form-field">
                  <label className="field-label">会话名称 *</label>
                  <input
                    className="input"
                    disabled={saving}
                    value={form.targetName}
                    onChange={(e) => setForm({ ...form, targetName: e.target.value })}
                    placeholder="例如：华东实施交付支持群"
                  />
                </div>
              )}

              {hasGroupInForm && (
                <div className="binding-trigger-row">
                  <span className="field-label" style={{ margin: 0 }}>
                    {hasMixedKindsInBatch ? '群聊触发时机（仅群聊）' : '群聊触发时机'}
                  </span>
                  <Segmented<GroupTriggerMode>
                    value={form.triggerMode}
                    onChange={(v) => setForm((prev) => ({ ...prev, triggerMode: v, triggerModeTouched: true }))}
                    options={[
                      { value: 'mention', label: '仅 @我 时' },
                      { value: 'all', label: '群内所有消息' },
                    ]}
                  />
                </div>
              )}

              <div className="form-field">
                <div className="binding-target-head">
                  <label className="field-label" style={{ margin: 0 }}>
                    <span>
                      关联项目
                      <span className="field-label-opt">
                        {settings.fallbackAllProjects
                          ? '（可选，留空则按需检索所有项目）'
                          : '（可选，留空则仅基于对话分析，不查本地项目）'}
                      </span>
                    </span>
                  </label>
                  <div className="binding-target-tools">
                    <button
                      ref={addProjectBtnRef}
                      type="button"
                      className="btn sm"
                      disabled={saving}
                      onClick={() => setProjectModalOpen(true)}
                    >
                      <Plus size={12} />
                      新增项目
                    </button>
                  </div>
                </div>
                {projects.length === 0 ? (
                  <div className="field-hint">
                    {settings.fallbackAllProjects
                      ? '暂未添加本地项目，保存后将仅基于对话分析（添加项目后可按需检索）'
                      : '暂未添加本地项目，保存后将仅基于对话分析'}
                  </div>
                ) : (
                  <div className="project-check-grid">
                    {projects.map((p) => {
                      const checked = form.projectIds.includes(p.id);
                      return (
                        <label key={p.id} className={`project-check${checked ? ' checked' : ''}`}>
                          <input
                            type="checkbox"
                            disabled={saving}
                            checked={checked}
                            onChange={() => toggleProjectInForm(p.id)}
                          />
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
                  disabled={saving}
                  value={form.hint}
                  onChange={(e) => setForm({ ...form, hint: e.target.value })}
                  placeholder="例如：优先排查 release/2.8 分支的华东仓配置"
                />
                {isBatchForm && batchMergeCount > 0 && (
                  <div className="field-hint">
                    已选会话中包含 {batchMergeCount} 条已有关联：专属提示词留空将保留原值，填写则统一覆盖
                    {hasGroupInForm ? '；未切换群聊触发时机则保留原设置' : ''}。
                  </div>
                )}
              </div>
            </ScrollArea>

            <div className="modal-foot">
              <button type="button" className="btn" disabled={saving} onClick={tryCloseModal}>
                取消
              </button>
              <button type="button" className="btn primary" disabled={saving} onClick={() => void handleSave()}>
                {saving ? '保存中...' : isBatchForm ? `批量保存 (${form.targets.length})` : '保存关联'}
              </button>
            </div>
          </div>
        </div>
      )}

      <ProjectFormModal
        open={projectModalOpen}
        nested
        onClose={closeProjectModal}
        onSaved={(created) => {
          setForm((prev) => ({
            ...prev,
            projectIds: prev.projectIds.includes(created.id) ? prev.projectIds : [...prev.projectIds, created.id],
          }));
        }}
      />
    </>
  );
}
