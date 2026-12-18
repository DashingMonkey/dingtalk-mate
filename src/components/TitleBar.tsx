import {
  ChevronDown,
  Copy,
  Minus,
  RefreshCw,
  Settings2,
  Square,
  X,
} from 'lucide-react';
import { isTauriRuntime, rpc, type DesktopPlatform } from '../bridge';
import { presetById } from '../lib';
import { useApp } from '../state';
import { BrandLogo } from './BrandLogo';

interface TitleBarProps {
  platform: DesktopPlatform;
  maximized: boolean;
}

export function TitleBar({ platform, maximized }: TitleBarProps) {
  const source = useApp((s) => s.source);
  const model = useApp((s) => s.model);
  const settings = useApp((s) => s.settings);
  const refreshing = useApp((s) => s.refreshingSource);
  const refreshSource = useApp((s) => s.refreshSource);
  const openSettings = useApp((s) => s.openSettings);
  const toast = useApp((s) => s.toast);

  const preset = presetById(model.presetId);
  const inTauri = isTauriRuntime();
  const isMac = platform === 'darwin';
  const showBrand = !isMac;
  const showWinControls = inTauri && !isMac;
  const engineReady = settings.demoMode || !preset.needsKey || model.hasKey;

  const engineLabel = settings.demoMode
    ? '演示模式'
    : `${preset.name} · ${model.model || '未选择模型'}`;
  const engineTitle = settings.demoMode
    ? '当前为本地演示模式 · 点击打开 AI 引擎与设置'
    : `${preset.name} · ${model.model || '未选择模型'}${engineReady ? '' : ' · 未配置 API Key'} · 点击配置模型`;

  const handleClose = async () => {
    if (settings.minimizeToTray) {
      toast('窗口已隐藏到系统托盘，后台持续监听钉钉消息', 'info');
    }
    await rpc('window.close');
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
          className={`live-pill ${source.ok ? 'ok' : 'warn'}`}
          onClick={() => openSettings('source')}
          title={
            source.paused
              ? source.pauseReason || '监听已暂停'
              : '查看钉钉本地 SQLite 只读监听状态'
          }
        >
          <span className="dot" />
          <span>
            {source.paused
              ? '监听已暂停'
              : source.ok
                ? `SQLite 只读监听中 · ${source.conversationCount} 会话`
                : '钉钉库未就绪'}
          </span>
        </button>
      </div>

      <div className="titlebar-right">
        <button
          type="button"
          className="btn sm"
          disabled={refreshing}
          onClick={() => void refreshSource()}
          title="立即读取一次本地钉钉 SQLite 快照"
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
          <span
            className={`provider-dot ${settings.demoMode ? 'accent' : engineReady ? 'ok' : 'warn'}`}
            aria-hidden="true"
          />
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
            <button
              type="button"
              className="win-btn"
              title="最小化"
              onClick={() => void rpc('window.minimize')}
            >
              <Minus size={14} />
            </button>
            <button
              type="button"
              className="win-btn"
              title={maximized ? '还原' : '最大化'}
              onClick={() => void rpc('window.toggleMaximize')}
            >
              {maximized ? <Copy size={12} /> : <Square size={12} />}
            </button>
            <button
              type="button"
              className="win-btn close"
              title={settings.minimizeToTray ? '隐藏到系统托盘（后台继续运行）' : '退出程序'}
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
