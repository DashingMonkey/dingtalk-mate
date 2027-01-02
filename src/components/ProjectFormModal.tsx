import { useCallback, useEffect, useRef, useState } from 'react';
import { FolderOpen, X } from 'lucide-react';
import { rpc } from '../bridge';
import { useApp } from '../state';
import type { PickDirectoryResult, Project } from '../../shared/api';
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

function projectToForm(project: Project | null | undefined): FormState {
  if (!project) return EMPTY_FORM;
  return {
    id: project.id,
    name: project.name,
    aliasesText: project.aliases.join(', '),
    path: project.path,
    notes: project.notes,
  };
}

export interface ProjectFormModalProps {
  open: boolean;
  project?: Project | null;
  /** 作为二级弹窗叠在另一弹窗之上时提升层级 */
  nested?: boolean;
  onClose: () => void;
  onSaved?: (project: Project) => void;
}

function ProjectFormModalContent({
  project = null,
  nested = false,
  onClose,
  onSaved,
}: Omit<ProjectFormModalProps, 'open'>) {
  const saveProject = useApp((s) => s.saveProject);
  const toast = useApp((s) => s.toast);

  const [form, setForm] = useState<FormState>(() => projectToForm(project));
  const [saving, setSaving] = useState(false);
  const [pickingFolder, setPickingFolder] = useState(false);
  const nameInputRef = useRef<HTMLInputElement>(null);
  const sessionRef = useRef(0);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  const modalBusy = saving || pickingFolder;

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      nameInputRef.current?.focus();
    });
    return () => {
      window.cancelAnimationFrame(raf);
      sessionRef.current += 1;
    };
  }, []);

  const tryClose = useCallback(() => {
    if (modalBusy) return;
    sessionRef.current += 1;
    onCloseRef.current();
  }, [modalBusy]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.isComposing || e.keyCode === 229) return;
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        tryClose();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => document.removeEventListener('keydown', onKey, true);
  }, [tryClose]);

  const pickFolder = async () => {
    if (pickingFolder || saving) return;
    const session = sessionRef.current;
    setPickingFolder(true);
    try {
      const res = await rpc<PickDirectoryResult>('app.pickDirectory', {
        initial: form.path || undefined,
      });
      if (session !== sessionRef.current) return;
      if (res.path) {
        setForm((prev) => ({ ...prev, path: res.path! }));
      }
    } catch (e) {
      if (session === sessionRef.current) toast(String(e), 'error');
    } finally {
      if (session === sessionRef.current) setPickingFolder(false);
    }
  };

  const handleSave = async () => {
    if (modalBusy) return;
    if (!form.name.trim() || !form.path.trim()) {
      toast('请填写项目名称与本地文件夹路径', 'error');
      return;
    }
    const session = sessionRef.current;
    setSaving(true);
    try {
      const aliases = form.aliasesText
        .split(/[,，、;\n]/)
        .map((s) => s.trim())
        .filter(Boolean);
      const saved = await saveProject({
        id: form.id,
        name: form.name.trim(),
        aliases,
        path: form.path.trim(),
        notes: form.notes.trim(),
      });
      if (session === sessionRef.current) {
        onSaved?.(saved);
        onClose();
      }
    } catch (e) {
      if (session === sessionRef.current) toast(String(e), 'error');
    } finally {
      if (session === sessionRef.current) setSaving(false);
    }
  };

  return (
    <div className={`modal-backdrop${nested ? ' is-nested' : ''}`} onMouseDown={tryClose}>
      <div
        className="modal"
        role="dialog"
        aria-modal="true"
        aria-label={form.id ? '编辑项目' : '新增项目'}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="modal-head">
          <h3>{form.id ? '编辑项目' : '新增项目'}</h3>
          <button type="button" className="win-btn" aria-label="关闭项目弹窗" disabled={modalBusy} onClick={tryClose}>
            <X size={15} />
          </button>
        </div>

        <ScrollArea layout="grow" viewportClassName="modal-body">
          <div className="form-field">
            <label className="field-label">项目名称 *</label>
            <input
              ref={nameInputRef}
              className="input"
              disabled={modalBusy}
              value={form.name}
              onChange={(e) => setForm((prev) => ({ ...prev, name: e.target.value }))}
              placeholder="例如：OMS 订单履约中台"
            />
          </div>

          <div className="form-field">
            <label className="field-label">项目别名（逗号分隔）</label>
            <input
              className="input"
              disabled={modalBusy}
              value={form.aliasesText}
              onChange={(e) => setForm((prev) => ({ ...prev, aliasesText: e.target.value }))}
              placeholder="例如：oms, 订单中心, 履约"
            />
          </div>

          <div className="form-field">
            <label className="field-label">本地项目目录 *</label>
            <div className="input-row">
              <input
                className="input mono"
                disabled={modalBusy}
                value={form.path}
                onChange={(e) => setForm((prev) => ({ ...prev, path: e.target.value }))}
                placeholder="/Users/you/repos/oms-core"
              />
              <button type="button" className="btn" disabled={modalBusy} onClick={() => void pickFolder()}>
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
              disabled={modalBusy}
              value={form.notes}
              onChange={(e) => setForm((prev) => ({ ...prev, notes: e.target.value }))}
              placeholder="技术栈、核心表、业务范围，例如：Spring Boot + MyBatis，负责下单与售后单"
            />
          </div>
        </ScrollArea>

        <div className="modal-foot">
          <button type="button" className="btn" disabled={modalBusy} onClick={tryClose}>
            取消
          </button>
          <button type="button" className="btn primary" disabled={modalBusy} onClick={() => void handleSave()}>
            {saving ? '保存中...' : '保存项目'}
          </button>
        </div>
      </div>
    </div>
  );
}

export function ProjectFormModal({ open, project = null, nested = false, onClose, onSaved }: ProjectFormModalProps) {
  if (!open) return null;
  return (
    <ProjectFormModalContent
      key={project?.id ?? '__new__'}
      project={project}
      nested={nested}
      onClose={onClose}
      onSaved={onSaved}
    />
  );
}
