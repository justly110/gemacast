import { useEffect, useState } from 'react';
import { getDeviceInfo, type DeviceInfoResponse } from 'tauri-plugin-device-info-api';
import { useAppStore } from './stores/app-store';
import { useToastStore } from './stores/toast-store';
import { tauriBridge } from './core/tauri-bridge';
import { getOrCreateDeviceId } from './core/persistence';
import { useTauriEvents } from './hooks/use-tauri-events';
import { useNetworkMonitor } from './hooks/use-network-monitor';
import { reconnectOnAppOpen } from './hooks/use-connection';
import { startListening } from './hooks/use-discovery';
import { AppShell } from './components/layout/AppShell';
import { applyTheme } from './core/theme';
import { swallow } from './core/background-errors';

function AppInner() {
  useTauriEvents();
  useNetworkMonitor();

  useEffect(() => {
    const mode = useAppStore.getState().settings.mode;
    startListening(mode);

    // Hardware back button double-press to exit logic
    window.history.pushState(null, '', '#root');
    let lastBackPressed = 0;

    const handlePopState = () => {
      if (window.location.hash === '') {
        const now = Date.now();
        if (now - lastBackPressed < 2000) {
          import('@tauri-apps/api/window')
            .then((m) => m.getCurrentWindow().close())
            .catch(swallow);
        } else {
          lastBackPressed = now;
          useToastStore.getState().show('info', '再次点击返回键退出应用');
          window.history.pushState(null, '', '#root');
        }
      }
    };

    let hiddenAt: number | null = null;
    const handleVisibility = () => {
      if (document.visibilityState === 'hidden') {
        hiddenAt = Date.now();
        return;
      }
      if (document.visibilityState !== 'visible') return;
      const backgroundedFor = hiddenAt === null ? 0 : Date.now() - hiddenAt;
      hiddenAt = null;
      reconnectOnAppOpen().catch(swallow);
      // MIUI/HyperOS can close the AAudio output stream and mute the active
      // AudioRecord while backgrounded or locked. Give the system a moment
      // before treating this as a real background excursion, then rebuild.
      if (backgroundedFor >= 1000) {
        tauriBridge.recoverAfterForeground().catch((error) => {
          console.warn('Foreground audio recovery failed:', error);
        });
      }
    };

    window.addEventListener('popstate', handlePopState);
    document.addEventListener('visibilitychange', handleVisibility);

    const handleThemeChange = () => {
      if (useAppStore.getState().settings.theme === 'system') {
        applyTheme('system');
      }
    };
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    media.addEventListener('change', handleThemeChange);

    return () => {
      window.removeEventListener('popstate', handlePopState);
      document.removeEventListener('visibilitychange', handleVisibility);
      media.removeEventListener('change', handleThemeChange);
    };
  }, []);

  return <AppShell />;
}

export function App() {
  const [ready, setReady] = useState(false);

  useEffect(() => {
    (async () => {
      let bestName = '未知安卓设备';
      let finalUuid = getOrCreateDeviceId();
      let localIp = '127.0.0.1';

      try {
        const rawInfo: DeviceInfoResponse = await getDeviceInfo();
        if (rawInfo.device_name) bestName = rawInfo.device_name;
        else if (rawInfo.manufacturer && rawInfo.model) {
          bestName = `${rawInfo.manufacturer} ${rawInfo.model}`;
        }
        finalUuid = rawInfo.uuid || rawInfo.android_id || finalUuid;
      } catch (e) {
        console.warn('Failed to fetch device info:', e);
      }

      try {
        localIp = await tauriBridge.getLocalIp();
      } catch (e) {
        console.warn('Failed to fetch local IP:', e);
      }

      useAppStore.getState().init({
        deviceId: finalUuid,
        deviceName: bestName,
        ip: localIp,
      });

      try {
        const modes = await tauriBridge.getConnectionStatus();
        useAppStore.getState().setAvailableModes(modes);
      } catch (e) {
        console.warn('Failed to fetch initial connection status:', e);
      }

      try {
        const supported = await tauriBridge.checkExclusiveSupport();
        useAppStore.getState().setExclusiveSupported(supported);
      } catch (e) {
        console.warn('Failed to probe exclusive mode support:', e);
      }

      const theme = useAppStore.getState().settings.theme;
      applyTheme(theme);

      await reconnectOnAppOpen().catch(swallow);

      setReady(true);
    })();
  }, []);

  if (!ready) {
    return (
      <div className="flex min-h-dvh items-center justify-center bg-background">
        <div className="flex h-16 w-16 items-center justify-center rounded-3xl border border-border/80 bg-background/50 backdrop-blur-2xl shadow-xl">
          <div className="h-7 w-7 animate-spin rounded-full border-2 border-primary border-t-transparent shadow-[0_0_12px_var(--color-primary)]" />
        </div>
      </div>
    );
  }

  return <AppInner />;
}
