import { ChevronDown, Copy, Minus, RefreshCw, Settings2, Square, X } from 'lucide-react';
import { isTauriRuntime, rpc, type DesktopPlatform } from '../bridge';
import { modelMissingReason, presetById } from '../lib';
import { useApp } from '../state';
import { BrandLogo } from './BrandLogo';

interface TitleBarProps {
  platform: DesktopPlatform;
  maximized: boolean;
}

export function TitleBar({ platform, maximized }: TitleBarProps) {
  const loaded = useApp((s) => s.loaded);
  const loadError = useApp((s) => s.loadError);
  const source = useApp((s) => s.source);
  const model = useApp((s) => s.model);
  const modelConfig = useApp((s) => s.modelConfig);
  const settings = useApp((s) => s.settings);
  const bindings = useApp((s) => s.bindings);
  const refreshing = useApp((s) => s.refreshingSource);
  const setPage = useApp((s) => s.setPage);
  const refreshSource = useApp((s) => s.refreshSource);
  const openSettings = useApp((s) => s.openSettings);
  const toast = useApp((s) => s.toast);

  const preset = presetById(model.presetId);
  const inTauri = isTauriRuntime();
  const isMac = platform === 'darwin';
  const showBrand = !isMac;
  const showWinControls = inTauri && !isMac;
  const triageReady = modelConfig.triageReady;
  const engineReady = triageReady && (!modelConfig.analyzeEnabled || modelConfig.analyzeReady);
  const sourceReady = source.configured || source.ok;
  const enabledBindingsCount = bindings.filter((b) => b.enabled).length;
  const isWhitelistMode = !settings.autoRecognizeUnbound;

  const pillAction = !loaded
    ? {
        tone: 'warn' as const,
        label: loadError ? '初始化失败' : '正在加载...',
        title: loadError || '正在加载工作台状态',
        onClick: () => openSettings('source'),
      }
    : !sourceReady
      ? {
          tone: 'warn' as const,
          label: '待配置：连接本机钉钉',
          title: '前往设置指定或检查本机钉钉数据目录',
          onClick: () => openSettings('source'),
        }
      : !triageReady
        ? {
            tone: 'warn' as const,
            label: '待配置：配置 AI 模型',
            title: '前往设置配置任务识别模型与 API Key',
            onClick: () => openSettings('providers'),
          }
        : source.paused
          ? {
              tone: 'warn' as const,
              label: '监听已暂停',
              title: source.pauseReason || '监听已暂停',
              onClick: () => openSettings('source'),
            }
          : source.ok
            ? isWhitelistMode && enabledBindingsCount === 0
              ? {
                  tone: 'warn' as const,
                  label: '白名单未启用会话',
                  title: '已开启「仅监听已关联会话」，但尚未启用任何会话，点击前往「会话」配置',
                  onClick: () => setPage('bindings'),
                }
              : isWhitelistMode
                ? {
                    tone: 'ok' as const,
                    label: `白名单监听中 · ${enabledBindingsCount} 会话`,
                    title: `仅监听已启用的 ${enabledBindingsCount} 个会话（钉钉共同步 ${source.conversationCount} 个会话），点击查看数据源状态`,
                    onClick: () => openSettings('source'),
                  }
                : {
                    tone: 'ok' as const,
                    label: `SQLite 只读监听中 · ${source.conversationCount} 会话`,
                    title: '查看钉钉本地 SQLite 只读监听状态',
                    onClick: () => openSettings('source'),
                  }
            : source.error
              ? {
                  tone: 'warn' as const,
                  label: '钉钉库未就绪',
                  title: source.error,
                  onClick: () => openSettings('source'),
                }
              : {
                  tone: 'accent' as const,
                  label: '正在连接钉钉…',
                  title: '正在完成首次钉钉本地只读同步',
                  onClick: () => openSettings('source'),
                };

  const formatSlot = (slot: { providerId: string; model: string } | null | undefined) => {
    if (!slot) return null;
    const prov = modelConfig.providers.find((p) => p.id === slot.providerId);
    return prov ? `${prov.name} / ${slot.model}` : slot.model;
  };
  const triageLabel = formatSlot(
    modelConfig.allocation.advancedSplit ? modelConfig.allocation.triage : modelConfig.allocation.unified,
  );
  const analyzeLabel = modelConfig.allocation.advancedSplit
    ? modelConfig.analyzeEnabled
      ? formatSlot(modelConfig.allocation.analyze)
      : '暂不启用'
    : triageLabel;
  const engineLabel = modelConfig.allocation.advancedSplit
    ? modelConfig.analyzeEnabled
      ? '识别 + 分析双模型'
      : `仅任务识别 · ${triageLabel || '未选择'}`
    : `${triageLabel || `${preset.name} · ${model.model || '未选择模型'}`}`;
  const slotMissingReason = (slot: { providerId: string; model: string } | null | undefined): string | null => {
    if (modelConfig.providers.length === 0) return '服务商未配置';
    if (!slot || !slot.model.trim()) return '未选择模型';
    const prov = modelConfig.providers.find((p) => p.id === slot.providerId);
    if (!prov) return '服务商未配置';
    return modelMissingReason({
      baseUrl: prov.baseUrl,
      model: slot.model,
      hasKey: prov.hasKey,
      requiresKey: prov.requiresKey,
    });
  };
  const triageMissing = !modelConfig.triageReady
    ? (slotMissingReason(modelConfig.allocation.triage) ?? '未就绪')
    : null;
  const analyzeMissing =
    modelConfig.analyzeEnabled && !modelConfig.analyzeReady
      ? (slotMissingReason(modelConfig.allocation.analyze) ?? '未就绪')
      : null;
  const splitStatusHint = triageMissing
    ? `任务识别${triageMissing}`
    : analyzeMissing
      ? `任务分析${analyzeMissing}`
      : '';
  const unifiedMissingReason = !engineReady
    ? (slotMissingReason(modelConfig.allocation.unified) ?? '模型未就绪')
    : null;
  const unifiedPrefix = triageLabel || (model.model ? `${preset.name} · ${model.model}` : preset.name);
  const engineTitle = modelConfig.allocation.advancedSplit
    ? `任务识别：${triageLabel || '未配置'} | 任务分析：${analyzeLabel || '未配置'}${splitStatusHint ? ` · ${splitStatusHint}` : ''} · 点击配置模型`
    : `${unifiedPrefix}${unifiedMissingReason ? ` · ${unifiedMissingReason}` : ''} · 点击配置模型`;

  const handleClose = async () => {
    try {
      await rpc('window.close');
      if (settings.minimizeToTray) {
        toast('窗口已隐藏到系统托盘，后台持续监听钉钉消息', 'info');
      }
    } catch (e) {
      toast(`窗口操作失败：${String(e)}`, 'error');
    }
  };

  const handleMinimize = () => {
    void rpc('window.minimize').catch((e) => toast(`最小化失败：${String(e)}`, 'error'));
  };

  const handleToggleMaximize = () => {
    void rpc('window.toggleMaximize').catch((e) => toast(`窗口缩放失败：${String(e)}`, 'error'));
  };

  return (
    <header className="titlebar" data-tauri-drag-region>
      <div className="titlebar-left" data-tauri-drag-region>
        {showBrand && (
          <>
            <div className="brand">
              <div className="brand-mark">
                <BrandLogo size={24} />
              </div>
              <span className="brand-name">DingTalkMate</span>
            </div>

            <span className="title-divider" />
          </>
        )}

        <button
          type="button"
          className={`live-pill ${pillAction.tone}`}
          onClick={pillAction.onClick}
          title={pillAction.title}
        >
          <span className="dot" />
          <span>{pillAction.label}</span>
        </button>
      </div>

      <div className="titlebar-right">
        <button
          type="button"
          className="btn sm"
          disabled={refreshing}
          onClick={() => void refreshSource()}
          title="立即同步本地钉钉（未配置模型前也可先拉取会话列表）"
        >
          <RefreshCw size={13} className={refreshing ? 'spin' : ''} />
          {refreshing ? '同步中' : '同步钉钉'}
        </button>

        <button
          type="button"
          className="engine-trigger"
          aria-haspopup="dialog"
          aria-label="AI 引擎与设置"
          title={engineTitle}
          onClick={() => openSettings('providers')}
        >
          <span className={`provider-dot ${engineReady ? 'ok' : 'warn'}`} aria-hidden="true" />
          <span className="engine-trigger-value">{engineLabel}</span>
          <ChevronDown size={13} className="engine-trigger-chev" aria-hidden="true" />
        </button>

        <button
          type="button"
          className="icon-btn title-icon-btn"
          aria-label="AI 引擎与设置"
          title="AI 引擎与设置"
          onClick={() => openSettings()}
        >
          <Settings2 size={15} />
        </button>

        {showWinControls && (
          <div className="win-controls">
            <button type="button" className="win-btn" title="最小化" aria-label="最小化窗口" onClick={handleMinimize}>
              <Minus size={14} />
            </button>
            <button
              type="button"
              className="win-btn"
              title={maximized ? '还原' : '最大化'}
              aria-label={maximized ? '还原窗口' : '最大化窗口'}
              onClick={handleToggleMaximize}
            >
              {maximized ? <Copy size={12} /> : <Square size={12} />}
            </button>
            <button
              type="button"
              className="win-btn close"
              title={settings.minimizeToTray ? '隐藏到系统托盘（后台继续运行）' : '退出程序'}
              aria-label={settings.minimizeToTray ? '隐藏到系统托盘' : '关闭窗口'}
              onClick={() => void handleClose()}
            >
              <X size={14} />
            </button>
          </div>
        )}
      </div>
    </header>
  );
}
