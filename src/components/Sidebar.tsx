import { FileDown, FolderGit2, Inbox, Link2, ShieldCheck } from 'lucide-react';
import { isActiveStatus, presetById } from '../lib';
import { useApp } from '../state';
import type { Page } from '../../shared/api';

export function Sidebar() {
  const page = useApp((s) => s.page);
  const setPage = useApp((s) => s.setPage);
  const openSettings = useApp((s) => s.openSettings);
  const openAuditExport = useApp((s) => s.openAuditExport);
  const auditEnabled = useApp((s) => s.settings.auditEnabled);
  const todos = useApp((s) => s.todos);
  const projects = useApp((s) => s.projects);
  const bindings = useApp((s) => s.bindings);
  const model = useApp((s) => s.model);

  const activeCount = todos.filter((t) => isActiveStatus(t.status)).length;
  const enabledBindings = bindings.filter((b) => b.enabled).length;
  const preset = presetById(model.presetId);

  const items: { id: Page; label: string; icon: typeof Inbox; badge?: number }[] = [
    { id: 'desk', label: '任务应答台', icon: Inbox, badge: activeCount },
    { id: 'projects', label: '项目资产库', icon: FolderGit2, badge: projects.length },
    { id: 'bindings', label: '会话关联', icon: Link2, badge: enabledBindings },
  ];

  return (
    <aside className="sidebar">
      <div className="nav-section-label">工作台</div>
      {items.map((item) => {
        const Icon = item.icon;
        return (
          <button
            key={item.id}
            type="button"
            className={`nav-btn${page === item.id ? ' active' : ''}`}
            onClick={() => setPage(item.id)}
          >
            <Icon size={16} />
            <span>{item.label}</span>
            {item.badge != null && item.badge > 0 && <span className="nav-badge">{item.badge}</span>}
          </button>
        );
      })}

      <div className="sidebar-footer">
        {auditEnabled && (
          <button
            type="button"
            className="audit-shortcut-btn"
            title="批量勾选近 30 天聊天记录与 AI 审计复盘导出 (.md)"
            onClick={openAuditExport}
          >
            <FileDown size={14} />
            <span>导出复盘记录</span>
          </button>
        )}
        <button
          type="button"
          className="engine-card"
          title="打开 AI 引擎与设置"
          onClick={() => openSettings('providers')}
        >
          <div className="engine-card-head">
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <ShieldCheck size={14} style={{ color: 'var(--accent)' }} />
              只读分析沙箱
            </span>
            <span className="readonly-tag">Read-Only</span>
          </div>
          <div className="engine-card-meta">{`${preset.name} / ${model.model || '未选择模型'}`}</div>
        </button>
      </div>
    </aside>
  );
}
