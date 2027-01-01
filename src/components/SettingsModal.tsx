import { useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  CheckCircle2,
  Database,
  Eye,
  EyeOff,
  FileDown,
  FolderOpen,
  Palette,
  Plus,
  Power,
  RefreshCw,
  Settings2,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  X,
} from 'lucide-react';
import { isTauriRuntime, rpc } from '../bridge';
import {
  ACCENT_THEMES,
  PROVIDER_PRESETS,
  THINKING_OPTIONS,
  formatRelativeTime,
  isLoopbackBaseUrl,
  presetById,
  sameApiOrigin,
} from '../lib';
import { useApp } from '../state';
import type {
  AuditStats,
  ModelProbe,
  ModelProviderInfo,
  ModelSlotRef,
  PickDirectoryResult,
  RemoteModelInfo,
  SettingsTab,
  ThemePref,
  ThinkingMode,
  UpdateCheck,
} from '../../shared/api';
import { confirmDialog } from './ConfirmDialog';
import { Segmented } from './Segmented';
import { Select } from './Select';
import { Toggle } from './Toggle';
import { InfoTip } from './InfoTip';
import { ScrollArea } from './ScrollArea';

const TABS: { id: SettingsTab; label: string }[] = [
  { id: 'providers', label: '模型服务' },
  { id: 'triage', label: '任务识别' },
  { id: 'source', label: '钉钉数据源' },
  { id: 'appearance', label: '外观与托盘' },
];

const ANALYZE_DISABLED_VALUE = '__disabled__';
const SLOT_SEP = '\u0000';

function encodeSlotRef(slot: ModelSlotRef | null | undefined): string {
  if (!slot || !slot.providerId || !slot.model) return '';
  return `${slot.providerId}${SLOT_SEP}${slot.model}`;
}

function decodeSlotRef(raw: string): ModelSlotRef | null {
  const idx = raw.indexOf(SLOT_SEP);
  if (idx <= 0) return null;
  const providerId = raw.slice(0, idx);
  const model = raw.slice(idx + 1);
  if (!providerId || !model) return null;
  return { providerId, model };
}

function formatContextTokens(tokens: number | null | undefined): string {
  if (!tokens || tokens <= 0) return '';
  if (tokens >= 1_000_000) {
    return `${(tokens / 1_000_000).toFixed(1).replace(/\.0$/, '')}M`;
  }
  if (tokens >= 1_000) {
    return `${Math.round(tokens / 1_000)}K`;
  }
  return String(tokens);
}

function chatEndpointPreview(baseUrl: string): string {
  const trimmed = baseUrl
    .trim()
    .replace(/\/+$/, '')
    .replace(/\/chat\/completions$/i, '')
    .replace(/\/+$/, '');
  if (!trimmed) return '';
  return `${trimmed}/chat/completions`;
}

export function SettingsModal() {
  const open = useApp((s) => s.settingsOpen);
  const loaded = useApp((s) => s.loaded);
  const tab = useApp((s) => s.settingsTab);
  const setTab = useApp((s) => s.setSettingsTab);
  const close = useApp((s) => s.closeSettings);
  const settings = useApp((s) => s.settings);
  const modelConfig = useApp((s) => s.modelConfig);
  const source = useApp((s) => s.source);
  const refreshingSource = useApp((s) => s.refreshingSource);
  const appVersion = useApp((s) => s.appVersion);
  const saveSettings = useApp((s) => s.saveSettings);
  const saveModelProvider = useApp((s) => s.saveModelProvider);
  const deleteModelProvider = useApp((s) => s.deleteModelProvider);
  const saveModelAllocation = useApp((s) => s.saveModelAllocation);
  const probeModel = useApp((s) => s.probeModel);
  const fetchRemoteModels = useApp((s) => s.fetchRemoteModels);
  const refreshSource = useApp((s) => s.refreshSource);
  const resetCursor = useApp((s) => s.resetCursor);
  const openAuditExport = useApp((s) => s.openAuditExport);
  const toast = useApp((s) => s.toast);

  const [auditStats, setAuditStats] = useState<AuditStats | null>(null);
  const [clearingAudit, setClearingAudit] = useState(false);

  // Provider pool draft state (`null` means creating a new provider from a preset)
  const [selectedProviderId, setSelectedProviderId] = useState<string | null>(modelConfig.providers[0]?.id ?? null);
  const [providerName, setProviderName] = useState(modelConfig.providers[0]?.name ?? 'DeepSeek');
  const [presetId, setPresetId] = useState(modelConfig.providers[0]?.presetId ?? 'deepseek');
  const [baseUrl, setBaseUrl] = useState(modelConfig.providers[0]?.baseUrl ?? 'https://api.deepseek.com');
  const [enabledModels, setEnabledModels] = useState<string[]>(modelConfig.providers[0]?.models ?? ['deepseek-flash']);
  const [thinking, setThinking] = useState<ThinkingMode>(modelConfig.providers[0]?.thinking ?? 'default');
  const [timeoutSecs, setTimeoutSecs] = useState(String(modelConfig.providers[0]?.timeoutSecs ?? 120));
  const [apiKey, setApiKey] = useState('');
  const [showKey, setShowKey] = useState(false);
  const [clearKey, setClearKey] = useState(false);
  const [savingModel, setSavingModel] = useState(false);
  const [savingAlloc, setSavingAlloc] = useState(false);
  const [deletingProvider, setDeletingProvider] = useState(false);
  const [probing, setProbing] = useState(false);
  const [probeRes, setProbeRes] = useState<ModelProbe | null>(null);
  const [fetchingModels, setFetchingModels] = useState(false);
  const [remoteModels, setRemoteModels] = useState<RemoteModelInfo[]>([]);
  const [manualModel, setManualModel] = useState('');
  const [checkingUpdate, setCheckingUpdate] = useState(false);

  // DingTalk draft state
  const [dingtalkDir, setDingtalkDir] = useState(settings.dingtalkDir);
  const [uid, setUid] = useState(settings.uid);
  const [pollSecs, setPollSecs] = useState(String(settings.pollIntervalSecs));
  const [savingSource, setSavingSource] = useState(false);
  const [resettingCursor, setResettingCursor] = useState(false);
  const wasOpenRef = useRef(false);
  const hydratedLoadedRef = useRef(false);
  const confirmingActionRef = useRef(false);
  const probeReqRef = useRef(0);
  const modelsReqRef = useRef(0);
  const dirPickSessionRef = useRef(0);

  const modelBusy = savingModel || savingAlloc || deletingProvider;
  const busyModal = modelBusy || savingSource || clearingAudit || resettingCursor;

  const hydrateProviderDraft = (prov: ModelProviderInfo, resetRemote: boolean) => {
    setSelectedProviderId(prov.id);
    setProviderName(prov.name);
    setPresetId(prov.presetId);
    setBaseUrl(prov.baseUrl);
    setEnabledModels(prov.models.length > 0 ? [...prov.models] : []);
    setThinking(prov.thinking);
    setTimeoutSecs(String(prov.timeoutSecs));
    setApiKey('');
    setShowKey(false);
    setClearKey(false);
    if (resetRemote) {
      setProbeRes(null);
      setRemoteModels([]);
      setManualModel('');
    }
  };

  useEffect(() => {
    if (!open) {
      wasOpenRef.current = false;
      hydratedLoadedRef.current = false;
      probeReqRef.current += 1;
      modelsReqRef.current += 1;
      dirPickSessionRef.current += 1;
      setProbing(false);
      setFetchingModels(false);
      return;
    }
    const justOpened = !wasOpenRef.current;
    wasOpenRef.current = true;
    const justFinishedLoading = loaded && !hydratedLoadedRef.current;
    if (loaded) {
      hydratedLoadedRef.current = true;
    }
    const selectedMissing =
      selectedProviderId !== null && !modelConfig.providers.some((p) => p.id === selectedProviderId);
    if (justOpened || justFinishedLoading || selectedMissing) {
      const alloc = modelConfig.allocation;
      const preferredId = alloc.advancedSplit
        ? (alloc.triage?.providerId ?? alloc.analyze?.providerId ?? alloc.unified?.providerId)
        : (alloc.unified?.providerId ?? alloc.triage?.providerId);
      const target = modelConfig.providers.find((p) => p.id === preferredId) ?? modelConfig.providers[0];
      if (target) {
        hydrateProviderDraft(target, true);
      } else {
        const fallbackPreset = presetById('deepseek');
        setSelectedProviderId(null);
        setProviderName(fallbackPreset.name);
        setPresetId(fallbackPreset.id);
        setBaseUrl(fallbackPreset.baseUrl);
        setEnabledModels(fallbackPreset.defaultModel ? [fallbackPreset.defaultModel] : []);
        setThinking('default');
        setTimeoutSecs('120');
        setApiKey('');
        setShowKey(false);
        setClearKey(false);
        setProbeRes(null);
        setRemoteModels([]);
        setManualModel('');
      }
    }
  }, [open, loaded, selectedProviderId, modelConfig.providers, modelConfig.allocation]);

  useEffect(() => {
    if (!open) return;
    setDingtalkDir(settings.dingtalkDir);
    setUid(settings.uid);
    setPollSecs(String(settings.pollIntervalSecs));
  }, [open, settings.dingtalkDir, settings.uid, settings.pollIntervalSecs]);

  useEffect(() => {
    if (!open || tab !== 'triage' || !settings.auditEnabled) return;
    let active = true;
    void rpc<AuditStats>('audit.stats')
      .then((st) => {
        if (active) setAuditStats(st);
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [open, tab, settings.auditEnabled]);

  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') {
        e.preventDefault();
        if (!busyModal) close();
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [open, close, busyModal]);

  const activePreset = presetById(presetId);
  const currentSavedProvider = selectedProviderId
    ? (modelConfig.providers.find((p) => p.id === selectedProviderId) ?? null)
    : null;
  const endpointPreview = chatEndpointPreview(baseUrl);
  const sameOriginAsSaved = currentSavedProvider ? sameApiOrigin(currentSavedProvider.baseUrl, baseUrl) : false;
  const storedKeyApplies = Boolean(currentSavedProvider?.hasKey) && sameOriginAsSaved;

  const remoteCtxMap = useMemo(() => new Map(remoteModels.map((m) => [m.id, m.contextTokens])), [remoteModels]);

  const modelChoices = useMemo(
    () => Array.from(new Set([...enabledModels, ...remoteModels.map((m) => m.id), ...activePreset.models])),
    [enabledModels, remoteModels, activePreset.models],
  );

  const allocOptions = useMemo(() => {
    const list: { value: string; label: string }[] = [];
    for (const p of modelConfig.providers) {
      for (const m of p.models) {
        list.push({
          value: encodeSlotRef({ providerId: p.id, model: m }),
          label: `${p.name} / ${m}`,
        });
      }
    }
    return list;
  }, [modelConfig.providers]);

  const analyzeOptions = useMemo(
    () => [...allocOptions, { value: ANALYZE_DISABLED_VALUE, label: '暂不启用（仅生成任务）' }],
    [allocOptions],
  );

  if (!open) return null;

  const tryClose = () => {
    if (busyModal) return;
    close();
  };

  const selectSavedProvider = (prov: ModelProviderInfo) => {
    probeReqRef.current += 1;
    modelsReqRef.current += 1;
    setProbing(false);
    setFetchingModels(false);
    hydrateProviderDraft(prov, true);
  };

  const selectPreset = (id: string) => {
    const p = presetById(id);
    // 若该非自定义服务商已在配置池中保存，直接切到它；否则新建一条独立配置档草稿，绝不覆盖已有服务商 Key
    if (p.id !== 'compatible') {
      const existing = modelConfig.providers.find((x) => x.presetId === p.id);
      if (existing) {
        selectSavedProvider(existing);
        return;
      }
    }
    probeReqRef.current += 1;
    modelsReqRef.current += 1;
    setProbing(false);
    setFetchingModels(false);
    setSelectedProviderId(null);
    setProviderName(p.name);
    setPresetId(p.id);
    setBaseUrl(p.baseUrl);
    setEnabledModels(p.defaultModel ? [p.defaultModel] : []);
    setThinking(p.id === 'ollama' ? 'disabled' : 'default');
    setTimeoutSecs(p.id === 'ollama' ? '90' : '120');
    setApiKey('');
    setClearKey(false);
    setShowKey(false);
    setRemoteModels([]);
    setProbeRes(null);
    setManualModel('');
  };

  const toggleModelEnabled = (id: string) => {
    setEnabledModels((prev) => {
      if (prev.includes(id)) {
        if (prev.length <= 1) {
          toast('每个服务商至少保留 1 个可用模型', 'warning');
          return prev;
        }
        return prev.filter((x) => x !== id);
      }
      return [...prev, id];
    });
  };

  const addManualModel = () => {
    const id = manualModel.trim();
    if (!id) return;
    setEnabledModels((prev) => (prev.includes(id) ? prev : [...prev, id]));
    setManualModel('');
  };

  const parseIntegerInRange = (raw: string, min: number, max: number, label: string): number | null => {
    const trimmed = raw.trim();
    if (!/^\d+$/.test(trimmed)) {
      toast(`${label}须为 ${min}~${max} 之间的整数`, 'error');
      return null;
    }
    const n = Number(trimmed);
    if (!Number.isSafeInteger(n) || n < min || n > max) {
      toast(`${label}须在 ${min}~${max} 秒之间`, 'error');
      return null;
    }
    return n;
  };

  const handleSaveModel = async () => {
    const parsedTimeout = parseIntegerInRange(timeoutSecs, 15, 600, '单轮超时');
    if (parsedTimeout === null) return;
    if (enabledModels.length === 0) {
      toast('请至少启用或添加一个可用模型', 'error');
      return;
    }
    const prevIds = new Set(modelConfig.providers.map((p) => p.id));
    setSavingModel(true);
    try {
      const savedCfg = await saveModelProvider({
        id: selectedProviderId,
        name: providerName.trim() || activePreset.name,
        presetId,
        baseUrl: baseUrl.trim(),
        models: enabledModels,
        thinking,
        timeoutSecs: parsedTimeout,
        apiKey: apiKey.trim() || undefined,
        clearKey: clearKey || (Boolean(currentSavedProvider) && !sameOriginAsSaved && !apiKey.trim()),
      });
      const targetProv =
        (selectedProviderId ? savedCfg.providers.find((p) => p.id === selectedProviderId) : null) ??
        savedCfg.providers.find((p) => !prevIds.has(p.id)) ??
        savedCfg.providers[savedCfg.providers.length - 1];
      if (targetProv) {
        hydrateProviderDraft(targetProv, false);
      }
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setSavingModel(false);
    }
  };

  const handleDeleteProvider = async () => {
    if (!currentSavedProvider || modelConfig.providers.length <= 1 || deletingProvider || confirmingActionRef.current) {
      return;
    }
    confirmingActionRef.current = true;
    let confirmed = false;
    try {
      confirmed = await confirmDialog({
        title: '删除模型服务商',
        message: `确定删除「${currentSavedProvider.name}」及其本机加密保存的 API Key 吗？`,
        confirmLabel: '删除',
        tone: 'danger',
      });
    } finally {
      confirmingActionRef.current = false;
    }
    if (!confirmed) return;
    setDeletingProvider(true);
    try {
      const nextCfg = await deleteModelProvider(currentSavedProvider.id);
      const fallback = nextCfg.providers[0];
      if (fallback) {
        hydrateProviderDraft(fallback, true);
      }
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setDeletingProvider(false);
    }
  };

  const updateAllocation = async (next: {
    advancedSplit: boolean;
    unified?: ModelSlotRef | null;
    triage?: ModelSlotRef | null;
    analyze?: ModelSlotRef | null;
  }) => {
    setSavingAlloc(true);
    try {
      await saveModelAllocation(next);
    } catch (e) {
      toast(String(e), 'error');
    } finally {
      setSavingAlloc(false);
    }
  };

  const handleToggleAdvancedSplit = (checked: boolean) => {
    const alloc = modelConfig.allocation;
    const firstSlot = decodeSlotRef(allocOptions[0]?.value ?? '');
    if (checked) {
      const nextTriage = alloc.triage ?? alloc.unified ?? firstSlot;
      const nextAnalyze = alloc.analyze === null ? null : (alloc.analyze ?? alloc.unified ?? firstSlot);
      void updateAllocation({
        advancedSplit: true,
        unified: alloc.unified ?? firstSlot,
        triage: nextTriage,
        analyze: nextAnalyze,
      });
    } else {
      const nextUnified = alloc.analyze ?? alloc.triage ?? alloc.unified ?? firstSlot;
      void updateAllocation({
        advancedSplit: false,
        unified: nextUnified,
        triage: alloc.triage,
        analyze: alloc.analyze,
      });
    }
  };

  const handleProbe = async () => {
    const parsedTimeout = parseIntegerInRange(timeoutSecs, 15, 600, '单轮超时');
    if (parsedTimeout === null) return;
    const probeModelId = enabledModels[0] || manualModel.trim();
    const reqId = ++probeReqRef.current;
    setProbing(true);
    setProbeRes(null);
    try {
      const res = await probeModel({
        providerId: selectedProviderId ?? undefined,
        presetId,
        baseUrl: baseUrl.trim(),
        model: probeModelId,
        timeoutSecs: parsedTimeout,
        apiKey: apiKey.trim() || undefined,
        ignoreStoredKey: clearKey || !sameOriginAsSaved,
      });
      if (reqId !== probeReqRef.current) return;
      setProbeRes(res);
    } catch (e) {
      if (reqId !== probeReqRef.current) return;
      setProbeRes({ ok: false, message: String(e), latencyMs: null });
    } finally {
      if (reqId === probeReqRef.current) {
        setProbing(false);
      }
    }
  };

  const handleFetchModels = async () => {
    const reqId = ++modelsReqRef.current;
    setFetchingModels(true);
    try {
      const list = await fetchRemoteModels({
        providerId: selectedProviderId ?? undefined,
        presetId,
        baseUrl: baseUrl.trim(),
        apiKey: apiKey.trim() || undefined,
        ignoreStoredKey: clearKey || !sameOriginAsSaved,
      });
      if (reqId !== modelsReqRef.current) return;
      setRemoteModels(list);
      toast(`已拉取 ${list.length} 个可用模型`, 'success');
    } catch (e) {
      if (reqId !== modelsReqRef.current) return;
      toast(`拉取模型列表失败：${String(e)}`, 'error');
    } finally {
      if (reqId === modelsReqRef.current) {
        setFetchingModels(false);
      }
    }
  };

  const pickDingtalkDir = async () => {
    const session = dirPickSessionRef.current;
    try {
      const res = await rpc<PickDirectoryResult>('app.pickDirectory', {
        initial: dingtalkDir || undefined,
      });
      if (session !== dirPickSessionRef.current) return;
      if (res.path) setDingtalkDir(res.path);
    } catch (e) {
      if (session === dirPickSessionRef.current) toast(String(e), 'error');
    }
  };

  const handleCheckUpdates = async () => {
    setCheckingUpdate(true);
    try {
      const result = await rpc<UpdateCheck>('app.checkUpdates');
      if (result.state === 'available') {
        toast(result.notes || '退出应用后手动替换程序，本机用户数据会保留。', 'info', {
          title: `发现新版本 ${result.version ?? ''}`,
          ttl: 0,
          action: {
            label: '打开下载页',
            run: () => {
              if (!result.url) return;
              void rpc('app.openExternal', { url: result.url }).catch((e) => toast(String(e), 'error'));
            },
          },
        });
      } else {
        toast(result.state === 'unconfigured' ? '尚未配置发布源。' : '暂无适用的新版本。', 'info');
      }
    } catch (e) {
      toast(`检查更新失败：${String(e)}`, 'error');
    } finally {
      setCheckingUpdate(false);
    }
  };

  return (
    <div className="modal-backdrop settings-backdrop" onMouseDown={tryClose}>
      <div
        className="settings-modal"
        role="dialog"
        aria-modal="true"
        aria-label="AI 引擎与设置"
        onMouseDown={(e) => e.stopPropagation()}
      >
        <header className="settings-modal-head">
          <div className="settings-modal-title">
            <span className="settings-modal-mark">
              <Settings2 size={15} />
            </span>
            <h2>AI 引擎与设置</h2>
            <span className="readonly-tag">
              <ShieldCheck size={11} style={{ verticalAlign: -1, marginRight: 3 }} />
              只读工具沙箱
            </span>
          </div>
          <button
            type="button"
            className="icon-btn"
            aria-label="关闭设置"
            title="关闭（Esc）"
            disabled={busyModal}
            onClick={tryClose}
          >
            <X size={15} />
          </button>
        </header>

        <nav className="settings-tabs" role="tablist" aria-label="设置分类">
          {TABS.map((item) => (
            <button
              key={item.id}
              type="button"
              role="tab"
              aria-selected={tab === item.id}
              className={tab === item.id ? 'active' : ''}
              onClick={() => setTab(item.id)}
            >
              {item.label}
            </button>
          ))}
        </nav>

        <div className="settings-modal-body">
          {tab === 'providers' && (
            <div className="providers-tab-shell">
              {/* 样式 2：紧贴 Tab 下方的极简一行模型分配细条 */}
              <div className="model-alloc-bar">
                <span className="model-alloc-title">模型分配</span>

                {!modelConfig.allocation.advancedSplit ? (
                  <div className="model-alloc-group single">
                    <span className="model-alloc-label">任务识别 + 任务分析</span>
                    <div className="model-alloc-select">
                      <Select
                        variant="block"
                        ariaLabel="任务识别 + 任务分析模型"
                        disabled={modelBusy || allocOptions.length === 0}
                        value={encodeSlotRef(modelConfig.allocation.unified)}
                        onChange={(v) => {
                          const slot = decodeSlotRef(v);
                          if (!slot) return;
                          const alloc = modelConfig.allocation;
                          const unifiedKey = encodeSlotRef(alloc.unified);
                          const unsplitDefaults =
                            encodeSlotRef(alloc.triage) === unifiedKey && encodeSlotRef(alloc.analyze) === unifiedKey;
                          void updateAllocation({
                            advancedSplit: false,
                            unified: slot,
                            triage: unsplitDefaults ? slot : alloc.triage,
                            analyze: unsplitDefaults ? slot : alloc.analyze,
                          });
                        }}
                        options={allocOptions}
                        placeholder="请先保存模型服务"
                      />
                    </div>
                  </div>
                ) : (
                  <div className="model-alloc-group split">
                    <div className="model-alloc-slot">
                      <span className="model-alloc-label">任务识别</span>
                      <div className="model-alloc-select">
                        <Select
                          variant="block"
                          ariaLabel="任务识别模型"
                          disabled={modelBusy || allocOptions.length === 0}
                          value={encodeSlotRef(modelConfig.allocation.triage)}
                          onChange={(v) => {
                            const slot = decodeSlotRef(v);
                            if (!slot) return;
                            void updateAllocation({
                              advancedSplit: true,
                              unified: modelConfig.allocation.unified,
                              triage: slot,
                              analyze: modelConfig.allocation.analyze,
                            });
                          }}
                          options={allocOptions}
                          placeholder="选择识别模型"
                        />
                      </div>
                    </div>
                    <div className="model-alloc-slot">
                      <span className="model-alloc-label">任务分析</span>
                      <div className="model-alloc-select">
                        <Select
                          variant="block"
                          ariaLabel="任务分析模型"
                          disabled={modelBusy || allocOptions.length === 0}
                          value={
                            modelConfig.allocation.analyze
                              ? encodeSlotRef(modelConfig.allocation.analyze)
                              : ANALYZE_DISABLED_VALUE
                          }
                          onChange={(v) => {
                            const slot = v === ANALYZE_DISABLED_VALUE ? null : decodeSlotRef(v);
                            void updateAllocation({
                              advancedSplit: true,
                              unified: modelConfig.allocation.unified,
                              triage: modelConfig.allocation.triage,
                              analyze: slot,
                            });
                          }}
                          options={analyzeOptions}
                          placeholder="选择分析模型"
                        />
                      </div>
                    </div>
                  </div>
                )}

                <div className="model-alloc-adv">
                  <span className="model-alloc-adv-label">高级设置</span>
                  <Toggle
                    checked={modelConfig.allocation.advancedSplit}
                    onChange={handleToggleAdvancedSplit}
                    disabled={modelBusy || allocOptions.length === 0}
                    label="高级设置"
                  />
                </div>
              </div>

              <div className="provider-layout">
                <ScrollArea layout="fill" visibility="subtle" viewportClassName="provider-list">
                  <div className="provider-section-label">当前模型服务</div>
                  {modelConfig.providers.map((prov) => {
                    const isSelected = selectedProviderId === prov.id;
                    const needsKey = prov.requiresKey ?? !isLoopbackBaseUrl(prov.baseUrl);
                    const ready = Boolean(prov.baseUrl.trim() && prov.models.length > 0 && (prov.hasKey || !needsKey));
                    const sub =
                      prov.models.length > 1
                        ? `${prov.models[0]} 等 ${prov.models.length} 个`
                        : prov.models[0] || '未选择模型';
                    return (
                      <button
                        key={prov.id}
                        type="button"
                        className={isSelected ? 'selected' : ''}
                        disabled={modelBusy}
                        onClick={() => selectSavedProvider(prov)}
                      >
                        <span className="provider-item-head">
                          <span className={`provider-dot ${ready ? 'ok' : 'warn'}`} />
                          <strong>{prov.name}</strong>
                        </span>
                        <small>{sub}</small>
                      </button>
                    );
                  })}
                  {selectedProviderId === null && (
                    <button type="button" className="selected">
                      <span className="provider-item-head">
                        <span className="provider-dot warn" />
                        <strong>{providerName.trim() || activePreset.name}（待保存）</strong>
                      </span>
                      <small>{enabledModels[0] || '未选择模型'}</small>
                    </button>
                  )}

                  <div className="preset-buttons">
                    <div className="preset-label">新增 / 切换服务商</div>
                    {PROVIDER_PRESETS.map((p) => (
                      <button
                        key={p.id}
                        type="button"
                        className={selectedProviderId === null && presetId === p.id ? 'selected' : ''}
                        disabled={modelBusy}
                        onClick={() => selectPreset(p.id)}
                        title={p.hint}
                      >
                        <Plus size={12} />
                        <span>{p.name}</span>
                        <span className="preset-tag">{p.tag}</span>
                      </button>
                    ))}
                  </div>
                </ScrollArea>

                <ScrollArea layout="fill" viewportClassName="provider-form">
                  <div className="field-pair">
                    <label>
                      <span style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                        服务商
                        <InfoTip text={activePreset.hint} />
                      </span>
                      <input
                        className="input"
                        value={providerName}
                        onChange={(e) => setProviderName(e.target.value)}
                        placeholder={activePreset.name}
                      />
                    </label>
                    <label>
                      思考强度
                      <Select
                        variant="block"
                        ariaLabel="思考强度"
                        value={thinking}
                        onChange={(v) => setThinking(v as ThinkingMode)}
                        options={THINKING_OPTIONS}
                      />
                    </label>
                  </div>

                  <div className="secret-field">
                    <div className="secret-field-head">
                      <span className="secret-field-label">
                        API Key
                        <span className="field-hint">
                          ·{' '}
                          {clearKey
                            ? '保存后清除'
                            : storedKeyApplies
                              ? '已保存'
                              : isLoopbackBaseUrl(baseUrl) || !activePreset.needsKey
                                ? '可留空'
                                : currentSavedProvider?.hasKey && !sameOriginAsSaved
                                  ? '跨服务商需重填'
                                  : '未保存'}
                        </span>
                        <InfoTip text="API Key 使用 AES-256-GCM 加密保存在本机，按服务商独立隔离，不会回显也不写入设置文件；修改不同服务商地址后旧 Key 不会跨源复用。" />
                      </span>
                    </div>
                    <div className="secret-input-wrap">
                      <input
                        type={showKey ? 'text' : 'password'}
                        className="mono"
                        autoComplete="off"
                        value={apiKey}
                        onChange={(e) => {
                          setApiKey(e.target.value);
                          if (e.target.value) setClearKey(false);
                        }}
                        placeholder={
                          clearKey
                            ? '保存后清除'
                            : storedKeyApplies
                              ? '留空则保持不变'
                              : isLoopbackBaseUrl(baseUrl) || !activePreset.needsKey
                                ? '可留空'
                                : 'sk-...'
                        }
                      />
                      <button
                        type="button"
                        className="icon-btn secret-toggle-btn"
                        title={showKey ? '隐藏 API Key' : '显示 API Key'}
                        aria-label={showKey ? '隐藏 API Key' : '显示 API Key'}
                        onClick={() => setShowKey((v) => !v)}
                      >
                        {showKey ? <EyeOff size={14} /> : <Eye size={14} />}
                      </button>
                      {storedKeyApplies && !clearKey && (
                        <button
                          type="button"
                          className="btn"
                          onClick={() => {
                            setApiKey('');
                            setClearKey(true);
                          }}
                        >
                          清除
                        </button>
                      )}
                    </div>
                    {clearKey && (
                      <div className="secret-meta warn">
                        <span>保存后将清除本机已保存的 API Key</span>
                        <button type="button" className="text-button" onClick={() => setClearKey(false)}>
                          撤销
                        </button>
                      </div>
                    )}
                  </div>

                  <label>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                      Base URL
                      {endpointPreview && <InfoTip text={`OpenAI 兼容接口地址，实际请求：${endpointPreview}`} />}
                    </span>
                    <input
                      className="input mono"
                      value={baseUrl}
                      onChange={(e) => {
                        const nextUrl = e.target.value;
                        probeReqRef.current += 1;
                        modelsReqRef.current += 1;
                        setProbing(false);
                        setFetchingModels(false);
                        if (apiKey && !sameApiOrigin(baseUrl, nextUrl)) {
                          setApiKey('');
                          setShowKey(false);
                        }
                        setBaseUrl(nextUrl);
                        if (!currentSavedProvider || !sameApiOrigin(currentSavedProvider.baseUrl, nextUrl)) {
                          setClearKey(false);
                        }
                      }}
                      placeholder="https://api.deepseek.com"
                    />
                  </label>

                  <section className="models-section">
                    <div className="models-section-head">
                      <span className="models-section-title">
                        可用模型
                        <span className="count-tag">
                          {enabledModels.length}/{modelChoices.length}
                        </span>
                      </span>
                      <span className="spacer" />
                      <button
                        type="button"
                        className="btn sm"
                        disabled={fetchingModels || !baseUrl.trim()}
                        onClick={() => void handleFetchModels()}
                      >
                        <RefreshCw size={12} className={fetchingModels ? 'spin' : ''} />
                        {fetchingModels ? '拉取中...' : '拉取模型列表'}
                      </button>
                    </div>
                    <div className="enabled-models">
                      {modelChoices.length === 0 && <div className="models-empty">暂无可用模型</div>}
                      {modelChoices.map((id) => {
                        const checked = enabledModels.includes(id);
                        const ctxLabel = formatContextTokens(remoteCtxMap.get(id));
                        return (
                          <div key={id} className={`model-card${checked ? ' is-default' : ''}`}>
                            <div className="model-row">
                              <button
                                type="button"
                                className="model-pick"
                                title={checked ? '点击取消勾选该模型' : '点击勾选加入顶部模型分配候选'}
                                onClick={() => toggleModelEnabled(id)}
                              >
                                <span className={`model-radio model-check${checked ? ' on' : ''}`}>
                                  {checked && <Check size={10} />}
                                </span>
                                <span className="model-id mono">{id}</span>
                                {ctxLabel && <span className="model-cap-tag remote">{ctxLabel}</span>}
                                {activePreset.supportsThinking && <span className="model-cap-tag accent">思考</span>}
                              </button>
                            </div>
                          </div>
                        );
                      })}
                      <div className="manual-model-row">
                        <input
                          className="input mono"
                          value={manualModel}
                          onChange={(e) => setManualModel(e.target.value)}
                          onKeyDown={(e) => {
                            if (e.key === 'Enter') {
                              e.preventDefault();
                              addManualModel();
                            }
                          }}
                          placeholder={`手动添加模型，如 ${activePreset.placeholderModel || 'model-id'}`}
                        />
                        <button type="button" className="btn sm" onClick={addManualModel}>
                          添加
                        </button>
                      </div>
                    </div>
                  </section>

                  <div className="field-pair">
                    <label>
                      单轮超时（秒）
                      <input
                        type="number"
                        min={15}
                        max={600}
                        className="input"
                        value={timeoutSecs}
                        onChange={(e) => setTimeoutSecs(e.target.value)}
                      />
                    </label>
                  </div>

                  <div className="form-actions">
                    {currentSavedProvider && modelConfig.providers.length > 1 && (
                      <button
                        type="button"
                        className="btn danger"
                        disabled={modelBusy}
                        onClick={() => void handleDeleteProvider()}
                      >
                        <Trash2 size={13} />
                        {deletingProvider ? '删除中...' : '删除服务商'}
                      </button>
                    )}
                    {probeRes && (
                      <span className={`probe-result ${probeRes.ok ? 'ok' : 'fail'}`} title={probeRes.message}>
                        {probeRes.ok && <CheckCircle2 size={13} />}
                        {probeRes.message}
                        {probeRes.latencyMs ? `（${probeRes.latencyMs}ms）` : ''}
                      </span>
                    )}
                    <span className="spacer" />
                    <button
                      type="button"
                      className="btn"
                      disabled={probing || modelBusy}
                      onClick={() => void handleProbe()}
                    >
                      {probing ? '测试中...' : '测试连通性'}
                    </button>
                    <button
                      type="button"
                      className="btn primary"
                      disabled={modelBusy}
                      onClick={() => void handleSaveModel()}
                    >
                      {savingModel ? '保存中...' : '保存服务商配置'}
                    </button>
                  </div>
                </ScrollArea>
              </div>
            </div>
          )}

          {tab === 'triage' && (
            <ScrollArea layout="fill" viewportClassName="tab-pane">
              <section className="settings-section">
                <div className="section-head">
                  <h2 className="section-title">
                    <Sparkles size={16} style={{ color: 'var(--accent)' }} />
                    任务识别、项目兜底与讨论归并
                  </h2>
                </div>

                <div className="setting-toggle-row">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                    <span style={{ fontWeight: 600 }}>允许全量项目库按需兜底</span>
                    <InfoTip text="当会话未绑定项目或关联项目里找不到相关资料时，允许任务分析阶段按需查阅所有项目名、别名和备注并展开检索。" />
                  </div>
                  <Toggle
                    checked={settings.fallbackAllProjects}
                    onChange={(v) => void saveSettings({ fallbackAllProjects: v })}
                    label="允许全量项目库按需兜底"
                  />
                </div>

                <div className="setting-toggle-row">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                    <span style={{ fontWeight: 600 }}>自动归并同一会话的后续讨论</span>
                    <InfoTip text="将未完成任务上下文提供给 AI，把对方后续补充或你自己的跟进回复自动归并到原任务时间线。" />
                  </div>
                  <Toggle
                    checked={settings.autoMergeFollowups}
                    onChange={(v) => void saveSettings({ autoMergeFollowups: v })}
                    label="自动归并同一会话的后续讨论"
                  />
                </div>

                <div className="setting-toggle-row">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                    <span style={{ fontWeight: 600 }}>自动过滤寒暄与纯确认消息</span>
                    <InfoTip text="如「收到」「谢谢」「好的」等非待办消息不进入进行中队列。" />
                  </div>
                  <Toggle
                    checked={settings.filterChitchat}
                    onChange={(v) => void saveSettings({ filterChitchat: v })}
                    label="自动过滤寒暄与纯确认消息"
                  />
                </div>

                <div className="routing-banner" style={{ marginTop: 12 }}>
                  <span>
                    数据外传提示：使用云端模型时，任务识别阶段会附带当前会话近 1 小时内最多 30 条（本机模型 24
                    条）非机器人聊天记录作为上下文；任务分析阶段在依赖前文时会附带近 30 分钟内最多 12
                    条一手原始上下文，且仅读取已授权项目目录内的非隐藏文件。
                  </span>
                </div>
              </section>

              <section className="settings-section" style={{ marginTop: 16 }}>
                <div className="section-head">
                  <h2 className="section-title">
                    <SlidersHorizontal size={16} style={{ color: 'var(--accent)' }} />
                    高级选项
                  </h2>
                </div>

                <div className="setting-toggle-row">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                    <span style={{ fontWeight: 600 }}>开启诊断审计</span>
                    <InfoTip text="默认关闭。开启后会在本机记录规则拦截、AI 分诊与原版回复快照（自动保留近 30 天），并在界面中显示复盘导出按钮，便于排查漏触发与优化提示词。" />
                  </div>
                  <Toggle
                    checked={settings.auditEnabled}
                    onChange={(v) => void saveSettings({ auditEnabled: v })}
                    label="开启诊断审计"
                  />
                </div>

                {settings.auditEnabled && (
                  <div className="audit-settings-panel">
                    <div className="audit-settings-meta">
                      {auditStats
                        ? `本机已记录 ${auditStats.triageLogCount} 条分诊/规则流水 · ${auditStats.detectionRunCount} 次分析快照（自动清理 30 天前）`
                        : '已开启本地审计：自动记录分诊流水与 AI 原版回复快照（保留近 30 天）'}
                    </div>
                    <div className="audit-settings-actions">
                      <button
                        type="button"
                        className="btn primary sm"
                        onClick={() => {
                          close();
                          openAuditExport();
                        }}
                      >
                        <FileDown size={13} />
                        批量导出复盘 (.md)
                      </button>
                      <button
                        type="button"
                        className="btn sm"
                        disabled={clearingAudit}
                        onClick={() => {
                          if (clearingAudit || confirmingActionRef.current) return;
                          confirmingActionRef.current = true;
                          void (async () => {
                            let confirmed = false;
                            try {
                              confirmed = await confirmDialog({
                                title: '清空审计日志',
                                message: '确定清空本机保存的分诊与分析审计日志吗？不会影响任务列表和钉钉原消息。',
                                confirmLabel: '清空日志',
                                tone: 'danger',
                              });
                            } finally {
                              confirmingActionRef.current = false;
                            }
                            if (!confirmed) return;
                            setClearingAudit(true);
                            try {
                              await rpc('audit.clear');
                              setAuditStats({ triageLogCount: 0, detectionRunCount: 0 });
                              toast('已清空本机审计日志', 'info');
                            } catch (e) {
                              toast(`清空失败：${String(e)}`, 'error');
                            } finally {
                              setClearingAudit(false);
                            }
                          })();
                        }}
                      >
                        <Trash2 size={12} />
                        {clearingAudit ? '清空中...' : '清空审计日志'}
                      </button>
                    </div>
                  </div>
                )}
              </section>
            </ScrollArea>
          )}

          {tab === 'source' && (
            <ScrollArea layout="fill" viewportClassName="tab-pane">
              <section className="settings-section">
                <div className="section-head">
                  <h2 className="section-title">
                    <Database size={16} style={{ color: 'var(--accent)' }} />
                    钉钉本地 SQLite 只读监听
                  </h2>
                  <div className="section-actions">
                    <button
                      type="button"
                      className="btn sm"
                      disabled={refreshingSource}
                      onClick={() => void refreshSource()}
                    >
                      <RefreshCw size={12} className={refreshingSource ? 'spin' : ''} />
                      {refreshingSource ? '同步中...' : '立即同步'}
                    </button>
                    <button
                      type="button"
                      className="btn sm"
                      disabled={resettingCursor}
                      onClick={() => {
                        if (resettingCursor || confirmingActionRef.current) return;
                        confirmingActionRef.current = true;
                        void (async () => {
                          let confirmed = false;
                          try {
                            confirmed = await confirmDialog({
                              title: '推进同步游标',
                              message: '确定将同步游标推进到当前最新时间吗？此时间之前的历史消息将不再被扫描。',
                              confirmLabel: '推进到最新',
                              tone: 'warning',
                            });
                          } finally {
                            confirmingActionRef.current = false;
                          }
                          if (!confirmed) return;
                          setResettingCursor(true);
                          try {
                            await resetCursor();
                          } finally {
                            setResettingCursor(false);
                          }
                        })();
                      }}
                    >
                      {resettingCursor ? '推进中...' : '游标推进到最新'}
                    </button>
                  </div>
                </div>

                <div className="routing-banner">
                  <span style={{ flex: 1 }}>
                    状态：
                    <strong>
                      {source.paused
                        ? source.pauseReason || '监听已暂停'
                        : source.ok
                          ? '已连接'
                          : source.error || '未连接'}
                    </strong>{' '}
                    · 版本 {source.version || '—'} · 会话 {source.conversationCount} · 消息 {source.messageCount} ·
                    上次同步 {formatRelativeTime(source.lastSyncAt)}
                    {source.paused && !source.configured && (
                      <>
                        {' · '}
                        <span style={{ color: 'var(--warn)' }}>
                          {source.lastSyncError || '尚未识别到本机钉钉账号，请先登录钉钉或在下方指定数据目录 / UID'}
                        </span>
                      </>
                    )}
                  </span>
                </div>

                <div className="form-grid">
                  <div className="form-field full">
                    <label className="field-label">钉钉账号数据目录</label>
                    <div className="input-row">
                      <input
                        className="input mono"
                        value={dingtalkDir}
                        onChange={(e) => setDingtalkDir(e.target.value)}
                        placeholder="留空自动扫描本地钉钉账号目录"
                      />
                      <button type="button" className="btn" onClick={() => void pickDingtalkDir()}>
                        <FolderOpen size={14} />
                        选择
                      </button>
                    </div>
                  </div>

                  <div className="form-field">
                    <label className="field-label">我的钉钉 UID</label>
                    <input
                      className="input mono"
                      value={uid}
                      onChange={(e) => setUid(e.target.value)}
                      placeholder="自动解析"
                    />
                  </div>

                  <div className="form-field">
                    <label className="field-label">轮询间隔（秒）</label>
                    <input
                      type="number"
                      min={3}
                      max={120}
                      placeholder="3~120"
                      className="input"
                      value={pollSecs}
                      onChange={(e) => setPollSecs(e.target.value)}
                    />
                  </div>
                </div>

                <div className="form-actions end">
                  <button
                    type="button"
                    className="btn primary"
                    disabled={savingSource}
                    onClick={() => {
                      const parsedPoll = parseIntegerInRange(pollSecs, 3, 120, '轮询间隔');
                      if (parsedPoll === null) return;
                      setSavingSource(true);
                      void saveSettings({
                        dingtalkDir: dingtalkDir.trim(),
                        uid: uid.trim(),
                        pollIntervalSecs: parsedPoll,
                      })
                        .then((ok) => {
                          if (ok) {
                            const latest = useApp.getState().settings;
                            setDingtalkDir(latest.dingtalkDir);
                            setUid(latest.uid);
                            setPollSecs(String(latest.pollIntervalSecs));
                            toast('已保存钉钉监听设置', 'success');
                          }
                        })
                        .finally(() => setSavingSource(false));
                    }}
                  >
                    {savingSource ? '保存中...' : '保存监听设置'}
                  </button>
                </div>
              </section>
            </ScrollArea>
          )}

          {tab === 'appearance' && (
            <ScrollArea layout="fill" viewportClassName="tab-pane">
              <section className="settings-section">
                <div className="section-head">
                  <h2 className="section-title">
                    <Palette size={16} style={{ color: 'var(--accent)' }} />
                    外观与系统托盘
                  </h2>
                  <Segmented<ThemePref>
                    value={settings.theme}
                    onChange={(theme) => void saveSettings({ theme })}
                    options={[
                      { value: 'system', label: '跟随系统' },
                      { value: 'light', label: '浅色' },
                      { value: 'dark', label: '深色' },
                    ]}
                  />
                </div>

                <div className="theme-swatch-grid">
                  {ACCENT_THEMES.map((t) => (
                    <button
                      key={t.id}
                      type="button"
                      className={`swatch-card${settings.accent === t.id ? ' active' : ''}`}
                      onClick={() => void saveSettings({ accent: t.id })}
                    >
                      <div
                        className="swatch-bar"
                        style={{
                          background: `linear-gradient(90deg, ${t.swatch}, ${t.secondary})`,
                        }}
                      />
                      <div style={{ fontWeight: 700, fontSize: 13 }}>{t.name}</div>
                    </button>
                  ))}
                </div>

                <div className="setting-toggle-row">
                  <div style={{ display: 'inline-flex', alignItems: 'center', gap: 2 }}>
                    <span style={{ fontWeight: 600 }}>关闭窗口时最小化到系统托盘</span>
                    <InfoTip text="点击关闭按钮仅隐藏窗口，软件在系统托盘持续运行并监听钉钉；可在托盘右键菜单随时彻底退出。" />
                  </div>
                  <Toggle
                    checked={settings.minimizeToTray}
                    onChange={(v) => void saveSettings({ minimizeToTray: v })}
                    label="关闭窗口时最小化到系统托盘"
                  />
                </div>

                <div className="form-actions end">
                  <span className="settings-version">
                    {appVersion ? `DingTalkMate v${appVersion}` : 'DingTalkMate'}
                  </span>
                  <button
                    type="button"
                    className="btn"
                    disabled={checkingUpdate}
                    onClick={() => void handleCheckUpdates()}
                  >
                    <RefreshCw size={13} className={checkingUpdate ? 'spin' : ''} />
                    {checkingUpdate ? '检查中...' : '检查更新'}
                  </button>
                  {isTauriRuntime() && (
                    <button type="button" className="btn danger" onClick={() => void rpc('app.quit')}>
                      <Power size={14} />
                      彻底退出 DingTalkMate
                    </button>
                  )}
                </div>
              </section>
            </ScrollArea>
          )}
        </div>
      </div>
    </div>
  );
}
