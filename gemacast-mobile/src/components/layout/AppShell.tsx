import { useState, useCallback, useEffect } from 'react';
import { DeviceInfo } from '../device/DeviceInfo';
import { StreamerList } from '../streamers/StreamerList';
import { ManualConnect } from '../streamers/ManualConnect';
import { ConnectionReadout } from '../latency/ConnectionReadout';
import { ToastContainer } from '../feedback/ToastContainer';
import { SettingsView } from '../settings/SettingsView';
import { BottomNav, type TabId } from './BottomNav';
import { useWakeLock } from '../../hooks/use-wake-lock';
import { useAppStore } from '../../stores/app-store';
import { releaseAllModalEntries, dispatchPopState } from '../../core/modal-history';

export function AppShell() {
  const keepScreenOn = useAppStore((s) => s.settings.keepScreenOn);
  useWakeLock(keepScreenOn);

  const [activeTab, setActiveTab] = useState<TabId>(() => {
    return window.location.hash.startsWith('#settings') ? 'settings' : 'home';
  });

  const handleTabChange = useCallback((tab: TabId) => {
    if (tab === 'settings') {
      if (!window.location.hash.startsWith('#settings')) {
        window.history.pushState({ tab: 'settings' }, '', '#settings');
      }
      setActiveTab('settings');
    } else {
      if (window.location.hash.startsWith('#settings')) {
        window.history.back();
      } else if (!window.location.hash.startsWith('#root')) {
        window.history.pushState(null, '', '#root');
      }
      setActiveTab('home');
    }
  }, []);

  useEffect(() => {
    const handlePopState = () => {
      // A dialog owns the press when its entry is on top of the stack; the tab
      // must then stay put while the dialog closes itself.
      if (dispatchPopState()) return;
      setActiveTab(window.location.hash.startsWith('#settings') ? 'settings' : 'home');
    };
    window.addEventListener('popstate', handlePopState);
    return () => window.removeEventListener('popstate', handlePopState);
  }, []);

  useEffect(() => {
    // A modal left open under the old tab would keep the document inert, so the
    // dialogs go with the view — and their history entries go with them.
    document.querySelectorAll('dialog[open]').forEach((el) => {
      try {
        (el as HTMLDialogElement).close();
      } catch {
        // Already closed; nothing to undo.
      }
    });
    releaseAllModalEntries();
  }, [activeTab]);

  return (
    <div className="relative min-h-dvh w-full overflow-hidden bg-background">
      {/* 极光流体背景装饰光晕 (Ambient Liquid Mesh Orbs) */}
      <div
        className="pointer-events-none fixed inset-0 z-0 overflow-hidden opacity-85 dark:opacity-65"
        aria-hidden="true"
      >
        {/* 左上角冰蓝/极光青色漫射光球 */}
        <div
          className="absolute -top-[14%] -left-[16%] h-[440px] w-[440px] rounded-full blur-[95px] animate-[aurora-flow-1_18s_ease-in-out_infinite]"
          style={{
            background:
              'radial-gradient(circle, rgba(6,182,212,0.55) 0%, rgba(14,165,233,0.24) 55%, transparent 76%)',
          }}
        />
        {/* 右中侧深空靛蓝/紫罗兰漫射光球 */}
        <div
          className="absolute top-[24%] -right-[18%] h-[500px] w-[500px] rounded-full blur-[105px] animate-[aurora-flow-2_22s_ease-in-out_infinite]"
          style={{
            background:
              'radial-gradient(circle, rgba(99,102,241,0.44) 0%, rgba(56,189,248,0.22) 58%, transparent 80%)',
          }}
        />
        {/* 底部中央柔和翡翠/天青透射微光（为悬浮 Dock 提供色彩折射基底） */}
        <div
          className="absolute -bottom-[12%] left-[8%] h-[420px] w-[420px] rounded-full blur-[90px] animate-[aurora-flow-3_20s_ease-in-out_infinite]"
          style={{
            background:
              'radial-gradient(circle, rgba(16,185,129,0.34) 0%, rgba(14,165,233,0.2) 55%, transparent 76%)',
          }}
        />
        {/* 右上侧轻盈水波高光 */}
        <div
          className="absolute top-[6%] right-[12%] h-[260px] w-[260px] rounded-full blur-[80px] opacity-60 dark:opacity-45"
          style={{
            background:
              'radial-gradient(circle, rgba(56,189,248,0.38) 0%, rgba(167,139,250,0.14) 60%, transparent 78%)',
          }}
        />
        {/* 微粒晶格遮罩，增添现代高保真玻璃噪点质感 */}
        <div className="absolute inset-0 bg-[radial-gradient(rgba(255,255,255,0.06)_1px,transparent_1px)] dark:bg-[radial-gradient(rgba(255,255,255,0.04)_1px,transparent_1px)] [background-size:20px_20px]" />
      </div>

      <ToastContainer />

      {/* 首页视图 */}
      <main
        className={`relative z-10 mx-auto h-dvh max-w-lg flex-col gap-4.5 px-4.5 overflow-hidden ${
          activeTab === 'home' ? 'flex animate-[fade-in_200ms_ease-out]' : 'hidden'
        }`}
        style={{
          paddingTop: 'calc(1.25rem + env(safe-area-inset-top, 0px))',
          paddingBottom: 'calc(5.75rem + env(safe-area-inset-bottom, 0px))',
        }}
      >
        <DeviceInfo />

        {/* 实时音频与网络状态仪表盘 */}
        <ConnectionReadout />

        <ManualConnect />
        <StreamerList />
      </main>

      {/* 设置视图 */}
      <div
        className={`relative z-10 mx-auto h-dvh max-w-lg flex-col overflow-hidden ${
          activeTab === 'settings' ? 'flex animate-[fade-in_200ms_ease-out]' : 'hidden'
        }`}
      >
        <SettingsView />
      </div>

      {/* 底部渐隐氛围遮罩，使滚动列表在悬浮 Dock 后方自然过渡 */}
      <div
        aria-hidden="true"
        className="pointer-events-none fixed inset-x-0 bottom-0 z-30 h-20 bg-gradient-to-t from-background/85 via-background/35 to-transparent"
      />

      {/* 底部悬浮胶囊 Dock 导航 */}
      <BottomNav activeTab={activeTab} onTabChange={handleTabChange} />
    </div>
  );
}
