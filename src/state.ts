import { create } from 'zustand';
import type {
  Binding,
  BindingSaveInput,
  Bootstrap,
  ConversationInfo,
  ModelInfo,
  ModelProbe,
  ModelProbeInput,
  ModelSaveInput,
  Page,
  Project,
  ProjectSaveInput,
  RemoteModelInfo,
  Settings,
  SettingsTab,
  SourceStatus,
  TaskIntent,
  Todo,
} from '../shared/api';
import { rpc } from './bridge';
import { isActiveStatus } from './lib';
import { applyAppearance } from './theme';
import { createToast, dropToast, pushToast, type Toast, type ToastOptions, type ToastTone } from './toast';

export type { Toast, ToastTone } from './toast';

export type DeskTab = 'active' | 'done' | 'voided' | 'ignored';

export interface BindingPrompt {
  todoId: string;
  targetName: string;
  targetKind: 'group' | 'direct';
  projects: Project[];
}

interface AppStore {
  loaded: boolean;
  loadError: string | null;
  page: Page;
  deskTab: DeskTab;
  intentFilter: TaskIntent | 'all';
  searchQuery: string;
  selectedId: string | null;
  settings: Settings;
  projects: Project[];
  bindings: Binding[];
  todos: Todo[];
  conversations: ConversationInfo[];
  source: SourceStatus;
  model: ModelInfo;
  appVersion: string;
  toasts: Toast[];
  bindingPrompt: BindingPrompt | null;
  refreshingSource: boolean;
  settingsOpen: boolean;
  settingsTab: SettingsTab;
  auditExportOpen: boolean;

  setPage: (page: Page) => void;
  openSettings: (tab?: SettingsTab) => void;
  closeSettings: () => void;
  setSettingsTab: (tab: SettingsTab) => void;
  openAuditExport: () => void;
  closeAuditExport: () => void;
  setDeskTab: (tab: DeskTab) => void;
  setIntentFilter: (intent: TaskIntent | 'all') => void;
  setSearchQuery: (q: string) => void;
  selectTodo: (id: string | null) => void;

  toast: (message: string, tone?: ToastTone, options?: ToastOptions) => void;
  dismissToast: (id: string) => void;
  dismissBindingPrompt: () => void;
  confirmBindingPrompt: (projectIds: string[]) => Promise<void>;

  load: () => Promise<void>;
  saveSettings: (patch: Partial<Settings>) => Promise<boolean>;
  refreshSource: () => Promise<void>;
  resetCursor: () => Promise<void>;

  saveProject: (input: ProjectSaveInput) => Promise<Project>;
  deleteProject: (id: string) => Promise<void>;

  saveBinding: (input: BindingSaveInput) => Promise<Binding>;
  deleteBinding: (id: string) => Promise<void>;
  toggleBinding: (id: string, enabled: boolean) => Promise<void>;

  completeTodo: (id: string, reply?: string) => Promise<boolean>;
  completeTodos: (ids: string[]) => Promise<boolean>;
  voidTodo: (id: string) => Promise<boolean>;
  voidTodos: (ids: string[]) => Promise<boolean>;
  stopTodo: (id: string) => Promise<boolean>;
  setTodoProjects: (id: string, projectIds: string[]) => Promise<boolean>;
  recheckTodo: (id: string) => Promise<void>;
  ignoreTodo: (id: string) => Promise<void>;
  deleteTodo: (id: string) => Promise<boolean>;
  deleteTodos: (ids: string[]) => Promise<boolean>;
  restoreTodos: (ids: string[]) => Promise<boolean>;
  saveDraft: (id: string, reply: string) => Promise<boolean>;
  copyText: (text: string, todoId?: string, label?: string) => Promise<void>;

  saveModel: (input: ModelSaveInput) => Promise<ModelInfo>;
  probeModel: (input?: ModelProbeInput) => Promise<ModelProbe>;
  fetchRemoteModels: (input?: ModelProbeInput) => Promise<RemoteModelInfo[]>;
}

const DEFAULT_SETTINGS: Settings = {
  theme: 'system',
  accent: 'jade',
  dingtalkDir: '',
  uid: '',
  pollIntervalSecs: 5,
  fallbackAllProjects: true,
  autoMergeFollowups: true,
  filterChitchat: true,
  minimizeToTray: true,
  auditEnabled: false,
};

const DEFAULT_SOURCE: SourceStatus = {
  configured: false,
  dir: null,
  version: null,
  uid: null,
  ok: false,
  error: null,
  paused: false,
  pauseReason: null,
  lastSyncAt: null,
  lastSyncError: null,
  conversationCount: 0,
  messageCount: 0,
  latestMessageAt: null,
  cursorMs: null,
  fingerprint: null,
};

const DEFAULT_MODEL: ModelInfo = {
  presetId: 'deepseek',
  baseUrl: 'https://api.deepseek.com',
  model: 'deepseek-flash',
  thinking: 'default',
  maxRounds: 24,
  timeoutSecs: 120,
  hasKey: false,
  requiresKey: true,
};

let loadSeq = 0;
let settingsQueue: Promise<void> = Promise.resolve();
const draftQueues = new Map<string, Promise<boolean>>();

export const useApp = create<AppStore>((set, get) => ({
  loaded: false,
  loadError: null,
  page: 'desk',
  deskTab: 'active',
  intentFilter: 'all',
  searchQuery: '',
  selectedId: null,
  settings: DEFAULT_SETTINGS,
  projects: [],
  bindings: [],
  todos: [],
  conversations: [],
  source: DEFAULT_SOURCE,
  model: DEFAULT_MODEL,
  appVersion: '',
  toasts: [],
  bindingPrompt: null,
  refreshingSource: false,
  settingsOpen: false,
  settingsTab: 'providers',
  auditExportOpen: false,

  setPage: (page) => set({ page }),
  openSettings: (tab) => set((s) => ({ settingsOpen: true, settingsTab: tab ?? s.settingsTab })),
  closeSettings: () => set({ settingsOpen: false }),
  setSettingsTab: (settingsTab) => set({ settingsTab }),
  openAuditExport: () => set({ auditExportOpen: true }),
  closeAuditExport: () => set({ auditExportOpen: false }),
  setDeskTab: (deskTab) => set({ deskTab }),
  setIntentFilter: (intentFilter) => set({ intentFilter }),
  setSearchQuery: (searchQuery) => set({ searchQuery }),
  selectTodo: (selectedId) => set({ selectedId }),

  toast: (message, tone = 'info', options) => {
    const next = createToast(tone, message, options);
    set((s) => ({ toasts: pushToast(s.toasts, next) }));
  },

  dismissToast: (id) => set((s) => ({ toasts: dropToast(s.toasts, id) })),

  dismissBindingPrompt: () => set({ bindingPrompt: null }),

  confirmBindingPrompt: async (projectIds) => {
    const prompt = get().bindingPrompt;
    if (!prompt) return;
    try {
      await rpc<Binding | null>('todo.rememberProjects', {
        id: prompt.todoId,
        projectIds,
      });
      await get().load();
      set({ bindingPrompt: null });
      const names = projectIds
        .map((pid) => get().projects.find((p) => p.id === pid)?.name)
        .filter((n): n is string => Boolean(n));
      get().toast(`已加入「${prompt.targetName}」的关联项目${names.length ? `：${names.join('、')}` : ''}`, 'success');
    } catch (e) {
      get().toast(`添加关联失败：${String(e)}`, 'error');
    }
  },

  load: async () => {
    const seq = ++loadSeq;
    try {
      const data = await rpc<Bootstrap>('app.bootstrap');
      if (seq !== loadSeq) return;
      applyAppearance(data.settings.theme, data.settings.accent);
      const prevSelected = get().selectedId;
      const exists = prevSelected && data.todos.some((t) => t.id === prevSelected);
      const firstActive = data.todos.find((t) => isActiveStatus(t.status));
      const fallbackId = exists ? prevSelected : (firstActive?.id ?? data.todos[0]?.id ?? null);
      set({
        loaded: true,
        loadError: null,
        settings: data.settings,
        projects: data.projects,
        bindings: data.bindings,
        todos: data.todos,
        conversations: data.conversations,
        source: data.source,
        model: data.model,
        appVersion: data.appVersion,
        selectedId: fallbackId,
      });
    } catch (e) {
      if (seq !== loadSeq) return;
      const msg = String(e);
      if (!get().loaded) {
        set({ loadError: msg });
      } else {
        get().toast(`刷新工作台数据失败：${msg}`, 'error');
      }
    }
  },

  saveSettings: async (patch) => {
    // 立即乐观更新界面外观，并将落盘请求按序串行化，防止快速连续切换多个开关时后端乱序覆写或错回滚
    const optimistic = { ...get().settings, ...patch };
    applyAppearance(optimistic.theme, optimistic.accent);
    set({ settings: optimistic });

    const run = settingsQueue.then(async () => {
      const payload = { ...get().settings, ...patch };
      const saved = await rpc<Settings>('settings.save', payload);
      loadSeq += 1;
      applyAppearance(saved.theme, saved.accent);
      set({ settings: saved });
    });
    settingsQueue = run.catch(() => {});
    try {
      await run;
      return true;
    } catch (e) {
      get().toast(`保存设置失败：${String(e)}`, 'error');
      await get().load();
      return false;
    }
  },

  refreshSource: async () => {
    if (get().refreshingSource) return;
    set({ refreshingSource: true });
    try {
      const source = await rpc<SourceStatus>('source.refresh');
      loadSeq += 1;
      set({ source });
      await get().load();
      if (source.paused) {
        get().toast(source.pauseReason || '监听已暂停，请先添加项目并配置 AI 引擎', 'info');
      } else if (source.ok) {
        get().toast('已完成钉钉本地只读同步', 'success');
      } else {
        get().toast(`同步失败：${source.error || '钉钉库未就绪'}`, 'error');
      }
    } catch (e) {
      await get().load();
      get().toast(`同步失败：${String(e)}`, 'error');
    } finally {
      set({ refreshingSource: false });
    }
  },

  resetCursor: async () => {
    try {
      const source = await rpc<SourceStatus>('source.resetCursor');
      loadSeq += 1;
      set({ source });
      get().toast('同步游标已推进到当前最新时间', 'success');
    } catch (e) {
      get().toast(`重置游标失败：${String(e)}`, 'error');
    }
  },

  saveProject: async (input) => {
    const saved = await rpc<Project>('project.save', input);
    await get().load();
    get().toast(input.id ? '已更新项目信息' : '已添加项目到资产库', 'success');
    return saved;
  },

  deleteProject: async (id) => {
    try {
      await rpc('project.delete', { id });
      await get().load();
      get().toast('已删除项目', 'info');
    } catch (e) {
      get().toast(`删除项目失败：${String(e)}`, 'error');
    }
  },

  saveBinding: async (input) => {
    const saved = await rpc<Binding>('binding.save', input);
    await get().load();
    get().toast(input.id ? '已更新会话关联' : '已保存会话关联', 'success');
    return saved;
  },

  deleteBinding: async (id) => {
    try {
      await rpc('binding.delete', { id });
      await get().load();
      get().toast('已删除关联规则', 'info');
    } catch (e) {
      get().toast(`删除关联失败：${String(e)}`, 'error');
    }
  },

  toggleBinding: async (id, enabled) => {
    try {
      await rpc('binding.toggle', { id, enabled });
      await get().load();
    } catch (e) {
      get().toast(`切换关联状态失败：${String(e)}`, 'error');
    }
  },

  completeTodo: async (id, reply) => {
    try {
      await rpc<Todo>('todo.complete', { id, reply });
      await get().load();
      get().toast('任务已标记完成', 'success');
      return true;
    } catch (e) {
      get().toast(`标记完成失败：${String(e)}`, 'error');
      return false;
    }
  },

  voidTodo: async (id) => {
    try {
      await rpc<Todo>('todo.void', { id });
      await get().load();
      get().toast('任务已作废', 'info');
      return true;
    } catch (e) {
      get().toast(`作废任务失败：${String(e)}`, 'error');
      return false;
    }
  },

  stopTodo: async (id) => {
    try {
      await rpc<Todo>('todo.stop', { id });
      await get().load();
      get().toast('已停止当前分析', 'info');
      return true;
    } catch (e) {
      get().toast(`停止分析失败：${String(e)}`, 'error');
      return false;
    }
  },

  setTodoProjects: async (id, projectIds) => {
    try {
      const updated = await rpc<Todo>('todo.setProjects', { id, projectIds });
      await get().load();
      const names = projectIds
        .map((pid) => get().projects.find((p) => p.id === pid)?.name)
        .filter((n): n is string => Boolean(n));
      const label = names.length > 0 ? `「${names.join('、')}」` : '所选项目';
      get().toast(
        updated.status === 'stopped'
          ? `已切换关联项目为${label}，点击「重新分析」按新项目重新分析`
          : `已切换关联项目为${label}`,
        'success',
      );
      return true;
    } catch (e) {
      get().toast(`切换关联项目失败：${String(e)}`, 'error');
      return false;
    }
  },

  recheckTodo: async (id) => {
    try {
      await rpc<Todo>('todo.recheck', { id });
      await get().load();
      get().toast('已重新发起分析', 'info');
    } catch (e) {
      get().toast(`重新分析失败：${String(e)}`, 'error');
    }
  },

  ignoreTodo: async (id) => {
    try {
      await rpc<Todo>('todo.ignore', { id });
      await get().load();
      get().toast('已移入已过滤', 'info');
    } catch (e) {
      get().toast(`忽略任务失败：${String(e)}`, 'error');
    }
  },

  completeTodos: async (ids) => {
    if (ids.length === 0) return true;
    const failed: string[] = [];
    let lastError = '';
    for (const id of ids) {
      try {
        await rpc('todo.complete', { id });
      } catch (e) {
        failed.push(id);
        lastError = String(e);
      }
    }
    await get().load();
    if (failed.length === 0) {
      get().toast(ids.length > 1 ? `已完成 ${ids.length} 个任务` : '任务已标记完成', 'success');
      return true;
    }
    get().toast(
      failed.length === ids.length
        ? `标记完成失败：${lastError}`
        : `已完成 ${ids.length - failed.length} 个任务，${failed.length} 个失败：${lastError}`,
      'error',
    );
    return false;
  },

  voidTodos: async (ids) => {
    if (ids.length === 0) return true;
    const failed: string[] = [];
    let lastError = '';
    for (const id of ids) {
      try {
        await rpc('todo.void', { id });
      } catch (e) {
        failed.push(id);
        lastError = String(e);
      }
    }
    await get().load();
    if (failed.length === 0) {
      get().toast(ids.length > 1 ? `已作废 ${ids.length} 个任务` : '任务已作废', 'info');
      return true;
    }
    get().toast(
      failed.length === ids.length
        ? `作废任务失败：${lastError}`
        : `已作废 ${ids.length - failed.length} 个任务，${failed.length} 个失败：${lastError}`,
      'error',
    );
    return false;
  },

  deleteTodo: async (id) => {
    return get().deleteTodos([id]);
  },

  restoreTodos: async (ids) => {
    if (ids.length === 0) return true;
    const failed: string[] = [];
    let lastError = '';
    for (const id of ids) {
      try {
        await rpc('todo.restore', { id });
      } catch (e) {
        failed.push(id);
        lastError = String(e);
      }
    }
    await get().load();
    if (failed.length === 0) {
      get().toast(ids.length > 1 ? `已还原 ${ids.length} 个任务` : '任务已还原到进行中', 'success');
      return true;
    }
    get().toast(
      failed.length === ids.length
        ? `还原任务失败：${lastError}`
        : `已还原 ${ids.length - failed.length} 个任务，${failed.length} 个失败：${lastError}`,
      'error',
    );
    return false;
  },

  deleteTodos: async (ids) => {
    if (ids.length === 0) return true;
    const failed: string[] = [];
    let lastError = '';
    for (const id of ids) {
      try {
        await rpc('todo.delete', { id });
      } catch (e) {
        failed.push(id);
        lastError = String(e);
      }
    }
    await get().load();
    if (failed.length === 0) {
      get().toast(ids.length > 1 ? `已永久删除 ${ids.length} 个任务` : '已永久删除任务', 'info');
      return true;
    }
    get().toast(
      failed.length === ids.length
        ? `删除任务失败：${lastError}`
        : `已删除 ${ids.length - failed.length} 个任务，${failed.length} 个失败：${lastError}`,
      'error',
    );
    return false;
  },

  saveDraft: async (id, reply) => {
    const prev = draftQueues.get(id) ?? Promise.resolve(true);
    const task = prev
      .catch(() => true)
      .then(async () => {
        try {
          const updated = await rpc<Todo>('todo.saveDraft', { id, reply });
          loadSeq += 1;
          set((s) => ({
            todos: s.todos.map((t) => (t.id === id ? updated : t)),
          }));
          return true;
        } catch (e) {
          get().toast(`保存草稿失败：${String(e)}`, 'error');
          return false;
        }
      });
    draftQueues.set(id, task);
    try {
      return await task;
    } finally {
      if (draftQueues.get(id) === task) {
        draftQueues.delete(id);
      }
    }
  },

  copyText: async (text, todoId, label = '答案') => {
    if (!text.trim()) return;
    try {
      await rpc('app.copy', { text });
      if (todoId) {
        const updated = await rpc<Todo>('todo.markCopied', { id: todoId }).catch(() => null);
        if (updated) {
          loadSeq += 1;
          set((s) => ({
            todos: s.todos.map((t) => (t.id === todoId ? updated : t)),
          }));
        }
      }
      get().toast(`已复制${label}，可直接粘贴到钉钉`, 'success');
      if (todoId) {
        // 复制成功后询问是否把本次命中、尚未关联的项目加入会话/联系人关联
        try {
          const candidates = await rpc<Project[]>('todo.bindingCandidates', { id: todoId });
          if (candidates.length > 0) {
            const todo = get().todos.find((t) => t.id === todoId);
            if (todo) {
              set({
                bindingPrompt: {
                  todoId,
                  targetName: todo.convType === 'single' ? todo.senderName || todo.convTitle : todo.convTitle,
                  targetKind: todo.convType === 'single' ? 'direct' : 'group',
                  projects: candidates,
                },
              });
            }
          }
        } catch {
          // 查询候选失败不影响复制结果
        }
      }
    } catch (e) {
      get().toast(`复制失败：${String(e)}`, 'error');
    }
  },

  saveModel: async (input) => {
    const saved = await rpc<ModelInfo>('model.save', input);
    loadSeq += 1;
    set({ model: saved });
    get().toast('AI 引擎配置已保存', 'success');
    return saved;
  },

  probeModel: async (input) => {
    return rpc<ModelProbe>('model.probe', input ?? {});
  },

  fetchRemoteModels: async (input) => {
    return rpc<RemoteModelInfo[]>('model.fetchModels', input ?? {});
  },
}));
