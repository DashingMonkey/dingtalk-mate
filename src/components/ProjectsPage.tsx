import { useEffect, useRef, useState } from 'react';
import { FolderGit2, FolderOpen, Pencil, Plus, Trash2, X } from 'lucide-react';
import { rpc } from '../bridge';
import { useApp } from '../state';
import type { PickDirectoryResult, Project } from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { ScrollArea } from './ScrollArea';

interface FormState {
  id: string | null;
  name: string;
  aliasesText: string;
  path: string;
  notes: string;
}

const EMPTY_FORM: FormState = {
  id: null,
  name: '',
  aliasesText: '',
  path: '',
  notes: '',
};

export function ProjectsPage() {
  const projects = useApp((s) => s.projects);
  const bindings = useApp((s) => s.bindings);
  const saveProject = useApp((s) => s.saveProject);
  const deleteProject = useApp((s) => s.deleteProject);
  const toast = useApp((s) => s.toast);

  const [modalOpen, setModalOpen] = useState(false);
  const [form, setForm] = useState<FormState>(EMPTY_FORM);
  const [saving, setSaving] = useState(false);
  const [pickingFolder, setPickingFolder] = useState(false);
  const [busyProjectIds, setBusyProjectIds] = useState<Set<string>>(() => new Set());
  const confirmingDeleteRef = useRef<Set<string>>(new Set());
  const modalSessionRef = useRef(0);

  const modalBusy = saving || pickingFolder;

  useEffect(() => {
    if (!modalOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!modalBusy) setModalOpen(false);
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [modalOpen, modalBusy]);

  const handleDeleteProject = async (p: Project) => {
    if (busyProjectIds.has(p.id) || confirmingDeleteRef.current.has(p.id)) return;
    confirmingDeleteRef.current.add(p.id);
    let confirmed = false;
    try {
      confirmed = await confirmDialog({
        title: '删除项目',
        message: `确定要删除项目「${p.name}」吗？相关联规则中的该项目引用也将被移除。`,
        confirmLabel: '删除',
        tone: 'danger',
      });
    } finally {
      confirmingDeleteRef.current.delete(p.id);
    }
    if (!confirmed) return;
    setBusyProjectIds((prev) => new Set(prev).add(p.id));
    try {
      await deleteProject(p.id);
    } finally {
      setBusyProjectIds((prev) => {
        const next = new Set(prev);
        next.delete(p.id);
        return next;
      });
    }
  };

  const openNew = () => {
    modalSessionRef.current += 1;
    setForm(EMPTY_FORM);
    setModalOpen(true);
  };

  const openEdit = (p: Project) => {
    modalSessionRef.current += 1;
    setForm({
      id: p.id,
      name: p.name,
      aliasesText: p.aliases.join(', '),
      path: p.path,
      notes: p.notes,
    });
    setModalOpen(true);
  };

  const tryCloseModal = () => {
    if (modalBusy) return;
    modalSessionRef.current += 1;
    setModalOpen(false);
  };

  const pickFolder = async () => {
    if (pickingFolder) return;
    const session = modalSessionRef.current;
    setPickingFolder(true);
    try {
      const res = await rpc<PickDirectoryResult>('app.pickDirectory', {
        initial: form.path || undefined,
      });
      if (session !== modalSessionRef.current) return;
      if (res.path) {
        setForm((prev) => ({ ...prev, path: res.path! }));
      }
    } catch (e) {
      if (session === modalSessionRef.current) toast(String(e), 'error');
    } finally {
      setPickingFolder(false);
    }
  };

  const handleSave = async () => {
    if (!form.name.trim() || !form.path.trim()) {
      toast('请填写项目名称与本地文件夹路径', 'error');
      return;
    }
    const session = modalSessionRef.current;
    setSaving(true);
    try {
      const aliases = form.aliasesText
        .split(/[,，、;\n]/)
        .map((s) => s.trim())
        .filter(Boolean);
      await saveProject({
        id: form.id,
        name: form.name.trim(),
        aliases,
        path: form.path.trim(),
        notes: form.notes.trim(),
      });
      if (session === modalSessionRef.current) setModalOpen(false);
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setSaving(false);
    }
  };

  return (
    <ScrollArea layout="fill" viewportClassName="page-scroll">
      <div className="page-inner">
        <div className="page-header">
          <h1 className="page-title">项目资产库</h1>
          <button type="button" className="btn primary" onClick={openNew}>
            <Plus size={15} />
            新增项目
          </button>
        </div>

        {projects.length === 0 ? (
          <div className="settings-section">
            <div className="empty-state">
              <FolderGit2 size={32} />
              <h3>还没有登记本地项目</h3>
              <button type="button" className="btn primary" onClick={openNew}>
                <Plus size={14} />
                添加第一个项目
              </button>
            </div>
          </div>
        ) : (
          <div className="cards-grid">
            {projects.map((p) => {
              const relatedBindings = bindings.filter((b) => b.projectIds.includes(p.id));
              return (
                <div key={p.id} className="asset-card">
                  <div className="asset-card-head">
                    <h3 className="asset-card-title">{p.name}</h3>
                    <div style={{ display: 'flex', gap: 4 }}>
                      <button
                        type="button"
                        className="win-btn"
                        title="编辑项目"
                        aria-label={`编辑项目 ${p.name}`}
                        onClick={() => openEdit(p)}
                      >
                        <Pencil size={14} />
                      </button>
                      <button
                        type="button"
                        className="win-btn close"
                        title="删除项目"
                        aria-label={`删除项目 ${p.name}`}
                        disabled={busyProjectIds.has(p.id)}
                        onClick={() => void handleDeleteProject(p)}
                      >
                        <Trash2 size={14} />
                      </button>
                    </div>
                  </div>

                  {p.aliases.length > 0 && (
                    <div className="tag-row">
                      {p.aliases.map((a) => (
                        <span key={a} className="alias-tag">
                          {a}
                        </span>
                      ))}
                    </div>
                  )}

                  <div className="asset-path mono">{p.path}</div>

                  <div className="asset-foot">
                    <span style={{ fontSize: 11.5, color: 'var(--text-3)' }}>
                      已关联 {relatedBindings.length} 个会话
                    </span>
                    <button
                      type="button"
                      className="btn sm ghost"
                      onClick={() => void rpc('app.openPath', { path: p.path }).catch((e) => toast(String(e), 'error'))}
                    >
                      <FolderOpen size={12} />
                      打开目录
                    </button>
                  </div>
                </div>
              );
            })}
          </div>
        )}
      </div>

      {modalOpen && (
        <div className="modal-backdrop" onMouseDown={tryCloseModal}>
          <div
            className="modal"
            role="dialog"
            aria-modal="true"
            aria-label={form.id ? '编辑项目资产' : '新增项目资产'}
            onMouseDown={(e) => e.stopPropagation()}
          >
            <div className="modal-head">
              <h3>{form.id ? '编辑项目资产' : '新增项目资产'}</h3>
              <button
                type="button"
                className="win-btn"
                aria-label="关闭项目弹窗"
                disabled={modalBusy}
                onClick={tryCloseModal}
              >
                <X size={15} />
              </button>
            </div>

            <ScrollArea layout="grow" viewportClassName="modal-body">
              <div className="form-field">
                <label className="field-label">项目名称 *</label>
                <input
                  className="input"
                  value={form.name}
                  onChange={(e) => setForm({ ...form, name: e.target.value })}
                  placeholder="例如：OMS 订单履约中台"
                />
              </div>

              <div className="form-field">
                <label className="field-label">项目别名（逗号分隔）</label>
                <input
                  className="input"
                  value={form.aliasesText}
                  onChange={(e) => setForm({ ...form, aliasesText: e.target.value })}
                  placeholder="例如：oms, 订单中心, 履约"
                />
              </div>

              <div className="form-field">
                <label className="field-label">本地项目目录 *</label>
                <div className="input-row">
                  <input
                    className="input mono"
                    value={form.path}
                    onChange={(e) => setForm({ ...form, path: e.target.value })}
                    placeholder="/Users/you/repos/oms-core"
                  />
                  <button type="button" className="btn" disabled={pickingFolder} onClick={() => void pickFolder()}>
                    <FolderOpen size={14} />
                    {pickingFolder ? '选择中...' : '浏览'}
                  </button>
                </div>
              </div>

              <div className="form-field">
                <label className="field-label">项目备注</label>
                <textarea
                  className="textarea"
                  rows={3}
                  value={form.notes}
                  onChange={(e) => setForm({ ...form, notes: e.target.value })}
                  placeholder="技术栈、核心表、业务范围，例如：Spring Boot + MyBatis，负责下单与售后单"
                />
              </div>
            </ScrollArea>

            <div className="modal-foot">
              <button type="button" className="btn" disabled={modalBusy} onClick={tryCloseModal}>
                取消
              </button>
              <button type="button" className="btn primary" disabled={modalBusy} onClick={() => void handleSave()}>
                {saving ? '保存中...' : '保存项目'}
              </button>
            </div>
          </div>
        </div>
      )}
    </ScrollArea>
  );
}
