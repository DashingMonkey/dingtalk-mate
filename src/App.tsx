import { useEffect, useState } from 'react';
import {
  detectPlatform,
  getWindowState,
  onChanged,
  onWindowState,
  revealWindow,
  syncNativeAppearance,
  type WindowState,
} from './bridge';
import { AuditExportModal } from './components/AuditExportModal';
import { BindingPromptModal } from './components/BindingPromptModal';
import { BindingsPage } from './components/BindingsPage';
import { ConfirmDialogHost } from './components/ConfirmDialog';
import { Inbox } from './components/Inbox';
import { ProjectsPage } from './components/ProjectsPage';
import { SettingsModal } from './components/SettingsModal';
import { Sidebar } from './components/Sidebar';
import { TitleBar } from './components/TitleBar';
import { Toasts } from './components/Toasts';
import { useApp } from './state';
import { applyAppearance, resolveTheme, watchSystemTheme } from './theme';

export default function App() {
  const loaded = useApp((s) => s.loaded);
  const loadError = useApp((s) => s.loadError);
  const page = useApp((s) => s.page);
  const theme = useApp((s) => s.settings.theme);
  const accent = useApp((s) => s.settings.accent);
  const load = useApp((s) => s.load);
  const [windowState, setWindowState] = useState<WindowState>(() => ({
    platform: detectPlatform(),
    maximized: false,
    fullScreen: false,
  }));

  useEffect(() => {
    let active = true;
    let unlistenChanged: (() => void) | undefined;
    let unlistenWindow: (() => void) | undefined;
    let loadingInFlight = false;
    let reloadQueued = false;

    const scheduleReload = () => {
      if (!active) return;
      if (loadingInFlight) {
        reloadQueued = true;
        return;
      }
      loadingInFlight = true;
      void load().finally(() => {
        loadingInFlight = false;
        if (active && reloadQueued) {
          reloadQueued = false;
          scheduleReload();
        }
      });
    };

    const applyWindowState = (next: WindowState) => {
      if (!active) return;
      setWindowState((prev) =>
        prev.platform === next.platform && prev.maximized === next.maximized && prev.fullScreen === next.fullScreen
          ? prev
          : next,
      );
    };

    void getWindowState().then(applyWindowState);

    void onWindowState(applyWindowState).then((fn) => {
      if (!active) fn();
      else unlistenWindow = fn;
    });

    loadingInFlight = true;
    void load().finally(() => {
      loadingInFlight = false;
      if (active) {
        void revealWindow();
        if (reloadQueued) {
          reloadQueued = false;
          scheduleReload();
        }
      }
    });

    void onChanged(() => {
      scheduleReload();
    }).then((fn) => {
      if (!active) fn();
      else unlistenChanged = fn;
    });

    return () => {
      active = false;
      unlistenChanged?.();
      unlistenWindow?.();
    };
  }, [load]);

  useEffect(() => {
    const syncVisibility = () => {
      document.documentElement.classList.toggle('page-hidden', document.hidden);
    };
    syncVisibility();
    document.addEventListener('visibilitychange', syncVisibility);
    return () => {
      document.removeEventListener('visibilitychange', syncVisibility);
      document.documentElement.classList.remove('page-hidden');
    };
  }, []);

  useEffect(() => {
    if (!loaded) return;
    const syncTheme = () => {
      applyAppearance(theme, accent);
      void syncNativeAppearance(theme, resolveTheme(theme) === 'dark');
    };
    syncTheme();
    return watchSystemTheme(theme, syncTheme);
  }, [loaded, theme, accent]);

  const shellClass = `shell platform-${windowState.platform}${windowState.fullScreen ? ' is-fullscreen' : ''}`;

  return (
    <div className={shellClass}>
      <TitleBar platform={windowState.platform} maximized={windowState.maximized} />
      <div className="workspace">
        <Sidebar />
        <main className="main-content">
          {!loaded ? (
            <div className="empty-state">
              {loadError ? (
                <>
                  <h3>DingTalkMate 初始化失败</h3>
                  <p style={{ maxWidth: 460 }}>{loadError}</p>
                  <button type="button" className="btn primary" onClick={() => void load()}>
                    重新加载
                  </button>
                </>
              ) : (
                <p>加载中...</p>
              )}
            </div>
          ) : page === 'desk' ? (
            <Inbox />
          ) : page === 'projects' ? (
            <ProjectsPage />
          ) : (
            <BindingsPage />
          )}
        </main>
      </div>
      <SettingsModal />
      <AuditExportModal />
      <BindingPromptModal />
      <ConfirmDialogHost />
      <Toasts />
    </div>
  );
}
