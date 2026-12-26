import { useEffect, useState } from 'react';
import { Link2, X } from 'lucide-react';
import { useApp } from '../state';
import { ScrollArea } from './ScrollArea';

/**
 * 复制答案后的轻量确认弹窗：询问是否把本次分析命中、尚未关联的项目
 * 加入当前会话（群聊 / 单聊）的关联，方便下次优先路由。
 */
export function BindingPromptModal() {
  const prompt = useApp((s) => s.bindingPrompt);
  const dismiss = useApp((s) => s.dismissBindingPrompt);
  const confirm = useApp((s) => s.confirmBindingPrompt);

  const [selected, setSelected] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (prompt) {
      setSelected(prompt.projects.map((p) => p.id));
      setSaving(false);
    }
  }, [prompt]);

  useEffect(() => {
    if (!prompt) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!saving) dismiss();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [prompt, dismiss, saving]);

  if (!prompt) return null;

  const tryDismiss = () => {
    if (saving) return;
    dismiss();
  };

  const toggle = (pid: string) => {
    setSelected((prev) => (prev.includes(pid) ? prev.filter((id) => id !== pid) : [...prev, pid]));
  };

  const handleConfirm = async () => {
    if (selected.length === 0 || saving) return;
    setSaving(true);
    try {
      await confirm(selected);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="modal-backdrop" onMouseDown={tryDismiss}>
      <div
        className="modal binding-prompt-modal"
        role="dialog"
        aria-modal="true"
        aria-label="是否加入关联"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="modal-head">
          <h3 style={{ display: 'inline-flex', alignItems: 'center', gap: 7 }}>
            <Link2 size={16} style={{ color: 'var(--accent)' }} />
            是否把命中项目加入关联？
          </h3>
          <button type="button" className="win-btn" aria-label="关闭弹窗" disabled={saving} onClick={tryDismiss}>
            <X size={15} />
          </button>
        </div>

        <ScrollArea layout="grow" viewportClassName="modal-body">
          <p className="binding-prompt-desc">
            将以下命中项目加入「<strong>{prompt.targetName}</strong>」（
            {prompt.targetKind === 'group' ? '群聊' : '单聊'}）的关联？
          </p>

          <div className="binding-prompt-list">
            {prompt.projects.map((p) => {
              const checked = selected.includes(p.id);
              return (
                <label key={p.id} className={`project-check binding-prompt-item${checked ? ' checked' : ''}`}>
                  <input type="checkbox" checked={checked} onChange={() => toggle(p.id)} />
                  <div style={{ minWidth: 0 }}>
                    <div className="binding-prompt-name">{p.name}</div>
                    <div className="field-hint mono" title={p.path}>
                      {p.path}
                    </div>
                  </div>
                </label>
              );
            })}
          </div>
        </ScrollArea>

        <div className="modal-foot">
          <button type="button" className="btn" disabled={saving} onClick={tryDismiss}>
            取消
          </button>
          <button
            type="button"
            className="btn primary"
            disabled={saving || selected.length === 0}
            onClick={() => void handleConfirm()}
          >
            {saving ? '添加中...' : '添加关联'}
          </button>
        </div>
      </div>
    </div>
  );
}
