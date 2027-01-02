import { create } from 'zustand';
import type {
  Binding,
  BindingSaveInput,
  Bootstrap,
  ConversationInfo,
  ModelAllocationInput,
  ModelConfigInfo,
  ModelInfo,
  ModelProbe,
  ModelProbeInput,
  ModelProviderSaveInput,
  ModelSaveInput,
  Page,
  Project,
  ProjectSaveInput,
  RemoteModelInfo,
  Settings,
  SettingsTab,
  SourceStatus,
  Todo,
} from '../shared/api';
import { rpc } from './bridge';
import { evictTodoImages } from './components/TimelineImages';
import { type DateFilter, canFallbackProjects, isActiveStatus, isModelReady, presetById } from './lib';
import { applyAppearance } from './theme';
import { createToast, dropToast, pushToast, type Toast, type ToastOptions, type ToastTone } from './toast';

export type { DateFilter } from './lib';
export type { Toast, ToastTone } from './toast';

export type DeskTab = 'active' | 'done' | 'voided' | 'ignored';

export interface BatchSaveBindingsResult {
  added: number;
  updated: number;
  failed: Array<{ targetId: string; targetName: string; error: string }>;
}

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
  dateFilter: DateFilter;
  customDateStart: string;
  customDateEnd: string;
  searchQuery: string;
  selectedId: string | null;
  settings: Settings;
  projects: Project[];
  bindings: Binding[];
  todos: Todo[];
  conversations: ConversationInfo[];
  source: SourceStatus;
  model: ModelInfo;
  modelConfig: ModelConfigInfo;
  appVersion: string;
  toasts: Toast[];
  bindingPrompt: BindingPrompt | null;
  refreshingSource: boolean;
  exportingTasks: boolean;
  settingsOpen: boolean;
  settingsTab: SettingsTab;
  auditExportOpen: boolean;

  setPage: (page: Page) => void;
  setExportingTasks: (exporting: boolean) => void;
  openSettings: (tab?: SettingsTab) => void;
  closeSettings: () => void;
  setSettingsTab: (tab: SettingsTab) => void;
  openAuditExport: () => void;
  closeAuditExport: () => void;
  setDeskTab: (tab: DeskTab) => void;
  setDateFilter: (filter: DateFilter) => void;
  setCustomDateRange: (start: string, end: string) => void;
  setSearchQuery: (q: string) => void;
  selectTodo: (id: string | null) => void;

  toast: (message: string, tone?: ToastTone, options?: ToastOptions) => void;
  dismissToast: (id: string) => void;
  dismissBindingPrompt: () => void;
  confirmBindingPrompt: (projectIds: string[]) => Promise<void>;

  load: () => Promise<void>;
  saveSettings: (patch: Partial<Settings>) => Promise<boolean>;
  refreshSource: (options?: { silent?: boolean }) => Promise<'ok' | 'busy' | 'error'>;
  resetCursor: () => Promise<void>;

  saveProject: (input: ProjectSaveInput) => Promise<Project>;
  deleteProject: (id: string) => Promise<void>;

  saveBinding: (input: BindingSaveInput) => Promise<Binding>;
  saveBindingsBatch: (inputs: BindingSaveInput[]) => Promise<BatchSaveBindingsResult>;
  deleteBinding: (id: string) => Promise<void>;
  toggleBinding: (id: string, enabled: boolean) => Promise<void>;

  completeTodo: (id: string, reply?: string) => Promise<boolean>;
  completeTodos: (ids: string[]) => Promise<boolean>;
  voidTodo: (id: string) => Promise<boolean>;
  voidTodos: (ids: string[]) => Promise<boolean>;
  stopTodo: (id: string) => Promise<boolean>;
  setTodoProjects: (id: string, projectIds: string[]) => Promise<boolean>;
  recheckTodo: (id: string) => Promise<boolean>;
  ignoreTodo: (id: string) => Promise<boolean>;
  deleteTodo: (id: string) => Promise<boolean>;
  deleteTodos: (ids: string[]) => Promise<boolean>;
  restoreTodos: (ids: string[]) => Promise<boolean>;
  saveDraft: (id: string, reply: string) => Promise<boolean>;
  copyText: (text: string, todoId?: string, label?: string) => Promise<void>;

  saveModel: (input: ModelSaveInput) => Promise<ModelInfo>;
  saveModelProvider: (input: ModelProviderSaveInput) => Promise<ModelConfigInfo>;
  deleteModelProvider: (id: string) => Promise<ModelConfigInfo>;
  saveModelAllocation: (input: ModelAllocationInput) => Promise<ModelConfigInfo>;
  probeModel: (input?: ModelProbeInput) => Promise<ModelProbe>;
  fetchRemoteModels: (input?: ModelProbeInput) => Promise<RemoteModelInfo[]>;
}

const DEFAULT_SETTINGS: Settings = {
  theme: 'system',
  accent: 'blue',
  dingtalkDir: '',
  uid: '',
  pollIntervalSecs: 5,
  autoRecognizeUnbound: true,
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

function deriveModelConfig(model: ModelInfo): ModelConfigInfo {
  const ready = isModelReady(model);
  const slot = model.model.trim() ? { providerId: 'default', model: model.model.trim() } : null;
  return {
    providers: [
      {
        id: 'default',
        name: presetById(model.presetId).name,
        presetId: model.presetId,
        baseUrl: model.baseUrl,
        models: model.model.trim() ? [model.model.trim()] : [],
        thinking: model.thinking,
        maxRounds: model.maxRounds,
        timeoutSecs: model.timeoutSecs,
        hasKey: model.hasKey,
        requiresKey: model.requiresKey,
      },
    ],
    allocation: {
      advancedSplit: false,
      unified: slot,
      triage: slot,
      analyze: slot,
    },
    triageReady: ready,
    analyzeEnabled: true,
    analyzeReady: ready,
  };
}

function primaryModelFromConfig(cfg: ModelConfigInfo, fallback: ModelInfo): ModelInfo {
  const slot = cfg.allocation.advancedSplit
    ? (cfg.allocation.analyze ?? cfg.allocation.triage ?? cfg.allocation.unified)
    : cfg.allocation.unified;
  const prov = (slot ? cfg.providers.find((p) => p.id === slot.providerId) : null) ?? cfg.providers[0];
  if (!prov) return fallback;
  return {
    presetId: prov.presetId,
    baseUrl: prov.baseUrl,
    model: slot?.model ?? prov.models[0] ?? '',
    thinking: prov.thinking,
    maxRounds: prov.maxRounds,
    timeoutSecs: prov.timeoutSecs,
    hasKey: prov.hasKey,
    requiresKey: prov.requiresKey,
  };
}

const DEFAULT_MODEL_CONFIG: ModelConfigInfo = deriveModelConfig(DEFAULT_MODEL);

let loadGen = 0;
let latestLoadPromise: Promise<void> = Promise.resolve();
let modelMutationSeq = 0;
const sliceVersions = {
  settings: 0,
  source: 0,
  model: 0,
};
let committedSettings: Settings = DEFAULT_SETTINGS;
let nextSettingsPatchId = 0;
let pendingSettingsPatches: Array<{ id: number; patch: Partial<Settings> }> = [];
let settingsQueue: Promise<void> = Promise.resolve();

interface TodoLocalPatch {
  epoch: number;
  draftSeq?: number;
  replyDraft?: string | null;
  draftUpdatedAt?: number;
  copiedSeq?: number;
  copiedAt?: number | null;
  copiedUpdatedAt?: number;
}

export type DraftSaveOutcome = 'ok' | 'skipped' | 'failed';

const todoEpochs = new Map<string, number>();
const draftQueues = new Map<string, Promise<DraftSaveOutcome>>();
let todoPatchSeq = 0;
const todoLocalPatches = new Map<string, TodoLocalPatch>();
let activeDraftFlusher: { todoId: string; flush: () => Promise<DraftSaveOutcome> } | null = null;

/** 由当前挂载的 TodoDetail 注册，供导出前显式刷盘尚未失焦或上次保存失败的脏草稿。 */
export function registerActiveDraftFlusher(todoId: string, flush: () => Promise<DraftSaveOutcome>): () => void {
  const entry = { todoId, flush };
  activeDraftFlusher = entry;
  return () => {
    if (activeDraftFlusher === entry) {
      activeDraftFlusher = null;
    }
  };
}

/** 串行保存单条任务回复草稿，并返回精确结果（ok / skipped / failed）。 */
export async function saveDraftOutcome(id: string, reply: string): Promise<DraftSaveOutcome> {
  const startEpoch = getTodoEpoch(id);
  const prev = draftQueues.get(id) ?? Promise.resolve<DraftSaveOutcome>('ok');
  const task: Promise<DraftSaveOutcome> = prev
    .catch((): DraftSaveOutcome => 'ok')
    .then(async (): Promise<DraftSaveOutcome> => {
      // 若排队期间发生了完成/作废/重跑/删除等生命周期变更，直接放弃陈旧草稿写入
      if (getTodoEpoch(id) !== startEpoch) return 'skipped';
      if (!useApp.getState().todos.some((t) => t.id === id)) return 'skipped';
      try {
        const updated = await rpc<Todo>('todo.saveDraft', { id, reply });
        if (getTodoEpoch(id) !== startEpoch) return 'skipped';
        const seq = ++todoPatchSeq;
        const prevPatch = todoLocalPatches.get(id);
        todoLocalPatches.set(id, {
          ...(prevPatch && prevPatch.epoch === startEpoch ? prevPatch : { epoch: startEpoch }),
          draftSeq: seq,
          replyDraft: updated.replyDraft,
          draftUpdatedAt: updated.updatedAt,
        });
        // 仅局部补丁 replyDraft 与 updatedAt，避免用陈旧快照覆盖并发状态变化
        useApp.setState((s) => ({
          todos: s.todos.map((t) =>
            t.id === id ? { ...t, replyDraft: updated.replyDraft, updatedAt: updated.updatedAt } : t,
          ),
        }));
        return 'ok';
      } catch (e) {
        // 若任务在途被删除或发生生命周期变更，不再弹出误导性草稿报错
        if (getTodoEpoch(id) !== startEpoch || !useApp.getState().todos.some((t) => t.id === id)) {
          return 'skipped';
        }
        useApp.getState().toast(`保存草稿失败：${String(e)}`, 'error');
        return 'failed';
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
}

/** 刷盘当前编辑中的回复草稿并仅等待目标任务的在途草稿落库；若本轮目标任务中有草稿真正保存失败则返回 false。 */
export async function flushPendingDrafts(targetIds?: string[]): Promise<boolean> {
  const targetSet = targetIds ? new Set(targetIds) : null;
  let allOk = true;
  if (activeDraftFlusher && (!targetSet || targetSet.has(activeDraftFlusher.todoId))) {
    const { flush } = activeDraftFlusher;
    try {
      const outcome = await flush();
      if (outcome === 'failed') {
        allOk = false;
      }
    } catch {
      allOk = false;
    }
  }
  while (draftQueues.size > 0) {
    const snapshot = Array.from(draftQueues.entries()).filter(([id]) => !targetSet || targetSet.has(id));
    if (snapshot.length === 0) break;
    const results = await Promise.allSettled(snapshot.map(([, p]) => p));
    results.forEach((r) => {
      if (r.status === 'rejected' || r.value === 'failed') {
        allOk = false;
      }
    });
  }
  return allOk;
}

function getTodoEpoch(id: string): number {
  return todoEpochs.get(id) ?? 0;
}

function bumpTodoEpoch(id: string): number {
  const next = getTodoEpoch(id) + 1;
  todoEpochs.set(id, next);
  todoLocalPatches.delete(id);
  return next;
}

function applySettingsPatches(base: Settings, patches: Array<{ patch: Partial<Settings> }>): Settings {
  let out = base;
  for (const entry of patches) {
    out = { ...out, ...entry.patch };
  }
  return out;
}

export const useApp = create<AppStore>((set, get) => ({
  loaded: false,
  loadError: null,
  page: 'desk',
  deskTab: 'active',
  dateFilter: 'all',
  customDateStart: '',
  customDateEnd: '',
  searchQuery: '',
  selectedId: null,
  settings: DEFAULT_SETTINGS,
  projects: [],
  bindings: [],
  todos: [],
  conversations: [],
  source: DEFAULT_SOURCE,
  model: DEFAULT_MODEL,
  modelConfig: DEFAULT_MODEL_CONFIG,
  appVersion: '',
  toasts: [],
  bindingPrompt: null,
  refreshingSource: false,
  exportingTasks: false,
  settingsOpen: false,
  settingsTab: 'providers',
  auditExportOpen: false,

  setPage: (page) => set({ page }),
  setExportingTasks: (exportingTasks) => set({ exportingTasks }),
  openSettings: (tab) => set((s) => ({ settingsOpen: true, settingsTab: tab ?? s.settingsTab })),
  closeSettings: () => set({ settingsOpen: false }),
  setSettingsTab: (settingsTab) => set({ settingsTab }),
  openAuditExport: () => set({ auditExportOpen: true }),
  closeAuditExport: () => set({ auditExportOpen: false }),
  setDeskTab: (deskTab) => set({ deskTab }),
  setDateFilter: (dateFilter) => set({ dateFilter }),
  setCustomDateRange: (customDateStart, customDateEnd) => set({ customDateStart, customDateEnd }),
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
    const gen = ++loadGen;
    const startVersions = { ...sliceVersions };
    const startPatchSeq = todoPatchSeq;
    const run = (async () => {
      try {
        const data = await rpc<Bootstrap>('app.bootstrap');
        if (gen !== loadGen) {
          // 若已被更新的并发 load() 取代，尾随等待其落盘后再返回，避免调用方读到尚未写入的旧 store 切片
          await latestLoadPromise;
          return;
        }

        // 分离 loadGen 与各切片修改版本号：即使在途 bootstrap 期间发生了设置/模型/游标/草稿写入，
        // 也绝不整包丢弃 bootstrap（杜绝首次加载永久卡死在「加载中...」），而是按切片合并最新状态。
        const settingsChanged = sliceVersions.settings !== startVersions.settings;
        const sourceChanged = sliceVersions.source !== startVersions.source;
        const modelChanged = sliceVersions.model !== startVersions.model;

        if (!settingsChanged && pendingSettingsPatches.length === 0) {
          committedSettings = data.settings;
        }
        const nextSettings =
          settingsChanged || pendingSettingsPatches.length > 0
            ? applySettingsPatches(committedSettings, pendingSettingsPatches)
            : data.settings;

        // 合并在本次 load() 启动后才成功落库的局部草稿/复制补丁，防止陈旧 bootstrap 快照闪回刚保存的回复草稿
        const mergedTodos = data.todos.map((t) => {
          const patch = todoLocalPatches.get(t.id);
          if (!patch) return t;
          if (patch.epoch !== getTodoEpoch(t.id)) {
            todoLocalPatches.delete(t.id);
            return t;
          }
          let out = t;
          let keepDraft = false;
          let keepCopied = false;
          if (
            patch.draftSeq !== undefined &&
            patch.draftSeq > startPatchSeq &&
            patch.draftUpdatedAt !== undefined &&
            t.updatedAt <= patch.draftUpdatedAt
          ) {
            out = {
              ...out,
              replyDraft: patch.replyDraft ?? null,
              updatedAt: Math.max(out.updatedAt, patch.draftUpdatedAt),
            };
            keepDraft = true;
          }
          if (
            patch.copiedSeq !== undefined &&
            patch.copiedSeq > startPatchSeq &&
            patch.copiedUpdatedAt !== undefined &&
            (t.copiedAt == null || (patch.copiedAt != null && t.copiedAt < patch.copiedAt))
          ) {
            out = {
              ...out,
              copiedAt: patch.copiedAt ?? null,
              updatedAt: Math.max(out.updatedAt, patch.copiedUpdatedAt),
            };
            keepCopied = true;
          }
          if (!keepDraft && !keepCopied) {
            todoLocalPatches.delete(t.id);
          }
          return out;
        });
        if (todoLocalPatches.size > 0) {
          const incomingIds = new Set(data.todos.map((t) => t.id));
          for (const [tid, patch] of todoLocalPatches) {
            const maxSeq = Math.max(patch.draftSeq ?? 0, patch.copiedSeq ?? 0);
            if (!incomingIds.has(tid) && maxSeq <= startPatchSeq) {
              todoLocalPatches.delete(tid);
            }
          }
        }

        applyAppearance(nextSettings.theme, nextSettings.accent);
        const prevSelected = get().selectedId;
        const exists = prevSelected && mergedTodos.some((t) => t.id === prevSelected);
        const firstActive = mergedTodos.find((t) => isActiveStatus(t.status));
        const fallbackId = exists ? prevSelected : (firstActive?.id ?? mergedTodos[0]?.id ?? null);
        set((s) => ({
          loaded: true,
          loadError: null,
          settings: nextSettings,
          projects: data.projects,
          bindings: data.bindings,
          todos: mergedTodos,
          conversations: data.conversations,
          source: sourceChanged ? s.source : data.source,
          model: modelChanged ? s.model : data.model,
          modelConfig: modelChanged ? s.modelConfig : (data.modelConfig ?? deriveModelConfig(data.model)),
          appVersion: data.appVersion,
          selectedId: fallbackId,
        }));
      } catch (e) {
        if (gen !== loadGen) {
          await latestLoadPromise;
          return;
        }
        const msg = String(e);
        if (!get().loaded) {
          set({ loadError: msg });
        } else {
          get().toast(`刷新工作台数据失败：${msg}`, 'error');
        }
      }
    })();
    latestLoadPromise = run;
    await run;
  },

  saveSettings: async (patch) => {
    // 基于服务端已提交快照 + 待提交队列计算乐观态，回滚与落盘全部在队列内串行完成，
    // 防止快速连点多个开关时前次响应回弹后一个开关，或失败脏状态污染后续保存。
    const patchId = ++nextSettingsPatchId;
    pendingSettingsPatches = [...pendingSettingsPatches, { id: patchId, patch }];
    sliceVersions.settings += 1;
    const optimistic = applySettingsPatches(committedSettings, pendingSettingsPatches);
    applyAppearance(optimistic.theme, optimistic.accent);
    set({ settings: optimistic });

    let ok = false;
    let errorMsg = '';
    const run = settingsQueue.then(async () => {
      try {
        const payload = { ...committedSettings, ...patch };
        const saved = await rpc<Settings>('settings.save', payload);
        committedSettings = saved;
        pendingSettingsPatches = pendingSettingsPatches.filter((p) => p.id !== patchId);
        sliceVersions.settings += 1;
        const merged = applySettingsPatches(committedSettings, pendingSettingsPatches);
        applyAppearance(merged.theme, merged.accent);
        set({ settings: merged });
        ok = true;
      } catch (e) {
        errorMsg = String(e);
        pendingSettingsPatches = pendingSettingsPatches.filter((p) => p.id !== patchId);
        sliceVersions.settings += 1;
        const reverted = applySettingsPatches(committedSettings, pendingSettingsPatches);
        applyAppearance(reverted.theme, reverted.accent);
        set({ settings: reverted });
        ok = false;
      }
    });
    settingsQueue = run.catch(() => {});
    await run;
    if (!ok) {
      get().toast(`保存设置失败：${errorMsg}`, 'error');
    }
    return ok;
  },

  refreshSource: async (options) => {
    if (get().refreshingSource) return 'busy';
    set({ refreshingSource: true });
    try {
      const source = await rpc<SourceStatus>('source.refresh');
      sliceVersions.source += 1;
      set({ source });
      await get().load();
      if (!source.paused && !source.ok) {
        get().toast(`同步失败：${source.error || '钉钉库未就绪'}`, 'error');
        return 'error';
      }
      if (!options?.silent) {
        if (source.paused) {
          const convCount = get().conversations.length || source.conversationCount;
          if (convCount > 0) {
            const { modelConfig } = get();
            const suffix = !modelConfig.triageReady ? '；配置好任务识别模型后将自动开始监听' : '';
            get().toast(`已同步 ${convCount} 个钉钉会话，可直接配置会话关联${suffix}`, 'success');
          } else {
            get().toast(source.pauseReason || '监听已暂停，请先配置可用的任务识别模型', 'info');
          }
        } else {
          get().toast('已完成钉钉本地只读同步', 'success');
        }
      }
      return 'ok';
    } catch (e) {
      await get().load();
      get().toast(`同步失败：${String(e)}`, 'error');
      return 'error';
    } finally {
      set({ refreshingSource: false });
    }
  },

  resetCursor: async () => {
    try {
      const source = await rpc<SourceStatus>('source.resetCursor');
      sliceVersions.source += 1;
      set({ source });
      get().toast('同步游标已推进到当前最新时间', 'success');
    } catch (e) {
      get().toast(`重置游标失败：${String(e)}`, 'error');
    }
  },

  saveProject: async (input) => {
    const saved = await rpc<Project>('project.save', input);
    await get().load();
    get().toast(input.id ? '已更新项目信息' : '已添加项目', 'success');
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

  saveBindingsBatch: async (inputs) => {
    if (inputs.length === 0) {
      return { added: 0, updated: 0, failed: [] };
    }
    let added = 0;
    let updated = 0;
    const failed: BatchSaveBindingsResult['failed'] = [];
    try {
      for (const input of inputs) {
        try {
          await rpc<Binding>('binding.save', input);
          if (input.id) updated += 1;
          else added += 1;
        } catch (e) {
          failed.push({
            targetId: input.targetId,
            targetName: input.targetName,
            error: String(e),
          });
        }
      }
    } finally {
      if (added + updated > 0) {
        await get().load();
      }
    }

    if (failed.length === 0) {
      if (inputs.length === 1) {
        get().toast(inputs[0].id ? '已更新会话关联' : '已保存会话关联', 'success');
      } else {
        const parts: string[] = [];
        if (added > 0) parts.push(`新增 ${added} 条`);
        if (updated > 0) parts.push(`合并更新 ${updated} 条`);
        get().toast(`批量保存完成：${parts.join('，')}`, 'success');
      }
    } else if (added + updated > 0) {
      get().toast(`已保存 ${added + updated} 条，${failed.length} 条失败：${failed[0].error}`, 'warning');
    } else {
      get().toast(`保存失败：${failed[0].error}`, 'error');
    }
    return { added, updated, failed };
  },

  deleteBinding: async (id) => {
    try {
      await rpc('binding.delete', { id });
      await get().load();
      get().toast('已删除会话关联', 'info');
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
    bumpTodoEpoch(id);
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
    bumpTodoEpoch(id);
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
    bumpTodoEpoch(id);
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
    bumpTodoEpoch(id);
    try {
      const updated = await rpc<Todo>('todo.setProjects', { id, projectIds });
      await get().load();
      const analyzeEnabled = get().modelConfig.analyzeEnabled;
      const allowFallback = canFallbackProjects(get().settings, get().projects);
      if (projectIds.length === 0) {
        get().toast(
          updated.status === 'stopped' && analyzeEnabled
            ? allowFallback
              ? '已清空关联项目，点击「开始分析」将按需检索所有项目或基于对话分析'
              : '已清空关联项目，点击「开始分析」将基于对话上下文分析'
            : '已清空关联项目',
          'success',
        );
      } else {
        const names = projectIds
          .map((pid) => get().projects.find((p) => p.id === pid)?.name)
          .filter((n): n is string => Boolean(n));
        const label = names.length > 0 ? `「${names.join('、')}」` : '所选项目';
        get().toast(
          updated.status === 'stopped' && analyzeEnabled
            ? `已切换关联项目为${label}，点击「开始分析」按新项目重新分析`
            : `已切换关联项目为${label}`,
          'success',
        );
      }
      return true;
    } catch (e) {
      get().toast(`切换关联项目失败：${String(e)}`, 'error');
      return false;
    }
  },

  recheckTodo: async (id) => {
    bumpTodoEpoch(id);
    try {
      await rpc<Todo>('todo.recheck', { id });
      await get().load();
      get().toast('已重新发起分析', 'info');
      return true;
    } catch (e) {
      get().toast(`重新分析失败：${String(e)}`, 'error');
      return false;
    }
  },

  ignoreTodo: async (id) => {
    bumpTodoEpoch(id);
    try {
      await rpc<Todo>('todo.ignore', { id });
      await get().load();
      get().toast('已移入已过滤', 'info');
      return true;
    } catch (e) {
      get().toast(`忽略任务失败：${String(e)}`, 'error');
      return false;
    }
  },

  completeTodos: async (ids) => {
    if (ids.length === 0) return true;
    for (const id of ids) bumpTodoEpoch(id);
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
    for (const id of ids) bumpTodoEpoch(id);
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
    for (const id of ids) bumpTodoEpoch(id);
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
    for (const id of ids) bumpTodoEpoch(id);
    const deleted: string[] = [];
    const failed: string[] = [];
    let lastError = '';
    for (const id of ids) {
      try {
        await rpc('todo.delete', { id });
        deleted.push(id);
      } catch (e) {
        failed.push(id);
        lastError = String(e);
      }
    }
    if (deleted.length > 0) {
      evictTodoImages(deleted);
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

  saveDraft: async (id, reply) => (await saveDraftOutcome(id, reply)) === 'ok',

  copyText: async (text, todoId, label = '答案') => {
    if (!text.trim()) return;
    try {
      await rpc('app.copy', { text });
      if (todoId) {
        const startEpoch = getTodoEpoch(todoId);
        const updated = await rpc<Todo>('todo.markCopied', { id: todoId }).catch(() => null);
        if (updated && getTodoEpoch(todoId) === startEpoch) {
          const seq = ++todoPatchSeq;
          const prevPatch = todoLocalPatches.get(todoId);
          todoLocalPatches.set(todoId, {
            ...(prevPatch && prevPatch.epoch === startEpoch ? prevPatch : { epoch: startEpoch }),
            copiedSeq: seq,
            copiedAt: updated.copiedAt,
            copiedUpdatedAt: updated.updatedAt,
          });
          set((s) => ({
            todos: s.todos.map((t) =>
              t.id === todoId ? { ...t, copiedAt: updated.copiedAt, updatedAt: updated.updatedAt } : t,
            ),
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
    const reqSeq = ++modelMutationSeq;
    const saved = await rpc<ModelInfo>('model.save', input);
    if (reqSeq === modelMutationSeq) {
      sliceVersions.model += 1;
      set({ model: saved, modelConfig: deriveModelConfig(saved) });
    }
    get().toast('AI 引擎配置已保存', 'success');
    await get().load();
    return saved;
  },

  saveModelProvider: async (input) => {
    const reqSeq = ++modelMutationSeq;
    const saved = await rpc<ModelConfigInfo>('model.saveProvider', input);
    if (reqSeq === modelMutationSeq) {
      sliceVersions.model += 1;
      set((s) => ({
        modelConfig: saved,
        model: primaryModelFromConfig(saved, s.model),
      }));
    }
    get().toast('模型服务配置已保存', 'success');
    return saved;
  },

  deleteModelProvider: async (id) => {
    const reqSeq = ++modelMutationSeq;
    const saved = await rpc<ModelConfigInfo>('model.deleteProvider', { id });
    if (reqSeq === modelMutationSeq) {
      sliceVersions.model += 1;
      set((s) => ({
        modelConfig: saved,
        model: primaryModelFromConfig(saved, s.model),
      }));
    }
    get().toast('已删除模型服务商', 'info');
    return saved;
  },

  saveModelAllocation: async (input) => {
    const reqSeq = ++modelMutationSeq;
    const saved = await rpc<ModelConfigInfo>('model.saveAllocation', input);
    if (reqSeq === modelMutationSeq) {
      sliceVersions.model += 1;
      set((s) => ({
        modelConfig: saved,
        model: primaryModelFromConfig(saved, s.model),
      }));
    }
    return saved;
  },

  probeModel: async (input) => {
    return rpc<ModelProbe>('model.probe', input ?? {});
  },

  fetchRemoteModels: async (input) => {
    return rpc<RemoteModelInfo[]>('model.fetchModels', input ?? {});
  },
}));
