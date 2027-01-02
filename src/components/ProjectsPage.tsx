import { useMemo, useRef, useState } from 'react';
import { FolderGit2, FolderOpen, Pencil, Plus, Trash2 } from 'lucide-react';
import { rpc } from '../bridge';
import { useApp } from '../state';
import type { Project } from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { ProjectFormModal } from './ProjectFormModal';
import { ScrollArea } from './ScrollArea';
import { Toggle } from './Toggle';

function getProjectPolicySub(opts: { isStrict: boolean; totalProjects: number; linkedProjects: number }): string {
  if (!opts.isStrict) {
    return opts.totalProjects === 0
      ? '添加本地项目后，当会话未关联项目或关联项目未找到依据时，允许 AI 按需检索'
      : `会话未关联项目或关联项目未找到依据时，允许 AI 按需检索下方 ${opts.totalProjects} 个项目`;
  }
  if (opts.totalProjects === 0) {
    return '仅允许 AI 检索会话已关联的项目，未关联项目的会话仅基于对话分析';
  }
  if (opts.linkedProjects === 0) {
    return '当前没有项目关联到已启用会话，新任务将不会自动读取下方任何项目，请前往「会话」关联';
  }
  return `仅允许 AI 检索会话已关联的项目（当前 ${opts.linkedProjects} / ${opts.totalProjects} 个已关联到启用会话），未关联项目的会话仅基于对话分析`;
}

export function ProjectsPage() {
  const settings = useApp((s) => s.settings);
  const projects = useApp((s) => s.projects);
  const bindings = useApp((s) => s.bindings);
  const saveSettings = useApp((s) => s.saveSettings);
  const deleteProject = useApp((s) => s.deleteProject);
  const toast = useApp((s) => s.toast);

  const [modalOpen, setModalOpen] = useState(false);
  const [editingProject, setEditingProject] = useState<Project | null>(null);
  const [busyProjectIds, setBusyProjectIds] = useState<Set<string>>(() => new Set());
  const confirmingDeleteRef = useRef<Set<string>>(new Set());

  const linkedProjectCount = useMemo(() => {
    const enabledBoundIds = new Set<string>();
    for (const b of bindings) {
      if (!b.enabled) continue;
      for (const pid of b.projectIds) enabledBoundIds.add(pid);
    }
    return projects.filter((p) => enabledBoundIds.has(p.id)).length;
  }, [bindings, projects]);

  const isStrictBoundOnly = !settings.fallbackAllProjects;

  const handleDeleteProject = async (p: Project) => {
    if (busyProjectIds.has(p.id) || confirmingDeleteRef.current.has(p.id)) return;
    confirmingDeleteRef.current.add(p.id);
    let confirmed = false;
    try {
      confirmed = await confirmDialog({
        title: '删除项目',
        message: `确定要删除项目「${p.name}」吗？会话关联与进行中任务中的该项目引用也将被移除。`,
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
    setEditingProject(null);
    setModalOpen(true);
  };

  const openEdit = (p: Project) => {
    setEditingProject(p);
    setModalOpen(true);
  };

  return (
    <>
      <ScrollArea layout="fill" viewportClassName="page-scroll">
        <div className="page-inner">
          <div className="page-header">
            <h1 className="page-title">项目</h1>
            <button type="button" className="btn primary" onClick={openNew}>
              <Plus size={15} />
              新增项目
            </button>
          </div>

          <div className={`policy-bar${isStrictBoundOnly ? ' is-strict' : ''}`}>
            <div className="policy-bar-left">
              <span className="policy-bar-title">仅检索会话已关联项目</span>
              <span className="policy-bar-sub">
                {getProjectPolicySub({
                  isStrict: isStrictBoundOnly,
                  totalProjects: projects.length,
                  linkedProjects: linkedProjectCount,
                })}
              </span>
            </div>
            <div className="policy-bar-right">
              <Toggle
                checked={isStrictBoundOnly}
                onChange={(v) => void saveSettings({ fallbackAllProjects: !v })}
                label="仅检索会话已关联项目"
              />
            </div>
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
                const disabledRelatedCount = relatedBindings.filter((b) => !b.enabled).length;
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
                        {disabledRelatedCount > 0 ? `（${disabledRelatedCount} 个已停用）` : ''}
                      </span>
                      <button
                        type="button"
                        className="btn sm ghost"
                        onClick={() =>
                          void rpc('app.openPath', { path: p.path }).catch((e) => toast(String(e), 'error'))
                        }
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
      </ScrollArea>

      <ProjectFormModal open={modalOpen} project={editingProject} onClose={() => setModalOpen(false)} />
    </>
  );
}
