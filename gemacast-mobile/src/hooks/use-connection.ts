import { useAppStore } from '../stores/app-store';
import { useToastStore } from '../stores/toast-store';
import { tauriBridge } from '../core/tauri-bridge';
import { GemaCastError } from '../core/error';
import { swallow } from '../core/background-errors';
import { getPresetConfig } from '../core/presets';
import {
  loadLastMode,
  loadLastStreamer,
  rememberPcName,
  saveLastMode,
  saveLastStreamer,
} from '../core/persistence';
import { ConnectionMode, Status } from '../core/types';
import type { AudioSource, DiscoveredStreamer, Result } from '../core/types';
import { ok, err } from '../core/types';

const store = useAppStore;
const toast = useToastStore;

/**
 * Open the phone-to-PC microphone right after a successful connection when the
 * "default microphone on" setting is enabled. Runs as explicit coexistence:
 * PC playback is not auto-paused, so both directions stay live.
 */
async function autoStartMicrophoneIfEnabled(
  streamer: DiscoveredStreamer,
  connectionMode: ConnectionMode,
): Promise<void> {
  if (!store.getState().settings.autoStartMicrophone) return;
  try {
    const current = await tauriBridge.getMicrophoneStatus().catch(() => null);
    if (current?.active) return;
    const state = store.getState();
    const ip = streamer.addr.split(':')[0];
    const mode = streamer.addr.startsWith('127.0.0.1') ? ConnectionMode.Adb : connectionMode;
    await tauriBridge.startMicrophoneToPc({
      ip,
      deviceId: state.deviceInfo.deviceId,
      deviceName: state.deviceInfo.deviceName,
      mode,
      autoPausePlayback: false,
    });
  } catch (error) {
    console.warn('Failed to auto-start microphone:', error);
    toast.getState().show('warning', '默认麦克风开启失败，可手动重试');
  }
}

const TERMINAL_CONNECT_ERROR_CODES = [
  'pairing_cancelled',
  'pairing_rejected',
  'pairing_expired',
  'authentication_failed',
  'pairing_capacity_exhausted',
  'pairing_persistence_failed',
  'unauthorized',
  'streamer_offline',
];

export function isTerminalConnectError(error: unknown): boolean {
  const message = error instanceof Error ? error.message : String(error);
  const normalized = message.toLowerCase();
  return TERMINAL_CONNECT_ERROR_CODES.some((code) => normalized.includes(code));
}

export function getPairingDecisionWarning(error: unknown): string | null {
  const message = error instanceof Error ? error.message : String(error);
  const normalized = message.toLowerCase();
  if (normalized.includes('pairing_cancelled') || normalized.includes('cancelled on the phone')) {
    return '配对已取消';
  }
  if (normalized.includes('pairing_rejected') || normalized.includes('rejected on the pc')) {
    return '电脑端拒绝了配对请求';
  }
  return null;
}

async function connectWithRetry(
  args: Parameters<typeof tauriBridge.connectToStreamer>[0],
  maxRetries: number,
  delayMs: number,
): Promise<void> {
  let lastError: unknown;
  for (let attempt = 0; attempt <= maxRetries; attempt++) {
    try {
      await tauriBridge.connectToStreamer(args);
      return;
    } catch (e) {
      lastError = e;
      if (isTerminalConnectError(e)) throw e;
      if (attempt < maxRetries) {
        console.warn(`Connection attempt ${attempt + 1} failed, retrying in ${delayMs}ms...`, e);
        await new Promise((r) => setTimeout(r, delayMs));
      }
    }
  }
  throw lastError;
}

export async function connectToStreamer(
  streamer: DiscoveredStreamer,
): Promise<Result<true, GemaCastError>> {
  store.getState().patch({
    isLoading: true,
    status: Status.Connecting,
    isSuspended: false,
    connectingStreamerId: streamer.deviceId,
  });

  try {
    const state = store.getState();
    const ip = streamer.addr.split(':')[0];
    const settings = state.settings;
    const config = getPresetConfig(settings.bufferPreset, settings.customJitterConfig);

    const isManual = streamer.deviceId.startsWith('manual-');
    const connectionMode = isManual ? ConnectionMode.Wifi : settings.mode;
    const transport =
      connectionMode === ConnectionMode.Usb
        ? 'usb'
        : connectionMode === ConnectionMode.Wifi
          ? 'wifi'
          : null;

    const args = {
      ip,
      deviceId: state.deviceInfo.deviceId,
      deviceName: state.deviceInfo.deviceName,
      mode: connectionMode,
      exclusiveMode: settings.exclusiveMode,
      jitterConfig: config,
      bitratePreset: settings.bitratePreset,
      customBitrateKbps: settings.customBitrateKbps,
      transport,
    };

    const isAdbMode = connectionMode === ConnectionMode.Adb;
    await connectWithRetry(args, isAdbMode ? 4 : 0, isAdbMode ? 500 : 300);

    tauriBridge
      .establishWebsocket({ streamerIp: ip, deviceId: state.deviceInfo.deviceId })
      .catch((e) => console.warn('WebSocket setup failed (non-fatal):', e));

    saveLastStreamer(streamer);
    saveLastMode(connectionMode);
    rememberPcName(streamer.deviceId, streamer.deviceName);

    store.getState().dismissError();
    store.getState().patch({
      connectedStreamer: streamer,
      connectingStreamerId: null,
      lastConnectedStreamer: streamer,
      lastConnectedMode: connectionMode,
      status: Status.Connected,
      connectionHealth: 'ok',
      reconnectAttempts: 0,
      isLoading: false,
    });

    void autoStartMicrophoneIfEnabled(streamer, connectionMode);

    fetchAudioSources(streamer);
    fetchProcessList(streamer);

    tauriBridge
      .getNetworkLinkPair()
      .then((pair) => store.getState().setNetworkLinkPair(pair))
      .catch((e) => console.warn('Failed to fetch network link pair:', e));

    const gainDb = store.getState().settings.gainDb;
    if (gainDb !== 0) {
      tauriBridge.setAudioGain({ gainDb }).catch((e) => {
        console.warn('Failed to re-apply audio gain:', e);
      });
    }

    return ok(true);
  } catch (e) {
    const pairingWarning = getPairingDecisionWarning(e);
    const error = pairingWarning ? GemaCastError.from(e) : GemaCastError.failedToStartPlayback(e);
    if (pairingWarning) {
      store.getState().dismissError();
      toast.getState().show('warning', pairingWarning);
    } else {
      store.getState().displayError(error);
    }
    store.getState().patch({
      isLoading: false,
      status: Status.Listening,
      connectingStreamerId: null,
      lastConnectedStreamer: isTerminalConnectError(e)
        ? null
        : store.getState().lastConnectedStreamer,
    });
    return err(error);
  }
}

let isDisconnecting = false;

export async function disconnect(
  forgetStreamer: boolean = true,
): Promise<Result<true, GemaCastError>> {
  const state = store.getState();

  if (state.status === Status.Listening || state.status === Status.Idle || isDisconnecting) {
    if (state.isLoading) store.getState().patch({ isLoading: false });
    return ok(true);
  }

  isDisconnecting = true;

  const streamer = state.connectedStreamer;
  const retainedStreamer = streamer ?? state.lastConnectedStreamer;

  store.getState().patch({
    status: Status.Listening,
    lastConnectedStreamer: forgetStreamer ? null : retainedStreamer,
    isSuspended: !forgetStreamer,
  });
  store.getState().setLoading(true);

  try {
    // Default microphone-on can leave the reverse direction running; stopping
    // it here keeps "disconnect" from leaving the phone mic hot.
    await tauriBridge.stopMicrophoneToPc().catch(swallow);
    if (!streamer) {
      store.getState().patch({
        connectedStreamer: null,
        lastConnectedStreamer: forgetStreamer ? null : retainedStreamer,
        status: Status.Listening,
        connectionHealth: 'ok',
        reconnectAttempts: 0,
        isLoading: false,
        isSuspended: !forgetStreamer,
        networkLinkPair: null,
        pcOutputVolume: null,
      });
      store.getState().resetMetrics();
      tauriBridge.notifyStreamingStopped().catch(swallow);
      if (forgetStreamer) toast.getState().show('info', '已断开连接');
      return ok(true);
    }

    try {
      const ip = streamer.addr.split(':')[0];
      await tauriBridge.disconnectFromStreamer({
        ip,
        deviceId: state.deviceInfo.deviceId,
      });
      await new Promise((r) => setTimeout(r, 150));
      tauriBridge.killPlayback().catch(swallow);
    } catch (e) {
      console.warn('disconnect_from_streamer IPC failed:', e);
      await new Promise((r) => setTimeout(r, 150));
      tauriBridge.killPlayback().catch(swallow);
    }

    store.getState().patch({
      connectedStreamer: null,
      lastConnectedStreamer: forgetStreamer ? null : retainedStreamer,
      status: Status.Listening,
      connectionHealth: 'ok',
      reconnectAttempts: 0,
      isLoading: false,
      isSuspended: !forgetStreamer,
      audioSources: [],
      currentAudioSource: { type: 'desktop' },
      streamerCapabilities: null,
      processList: [],
      networkLinkPair: null,
      pcOutputVolume: null,
    });
    store.getState().resetMetrics();
    if (forgetStreamer) toast.getState().show('info', 'Disconnected');
    return ok(true);
  } finally {
    isDisconnecting = false;
  }
}

export function handleStreamerTimeout(deviceId: string) {
  const state = store.getState();
  const list = state.discoveredStreamers.filter((s) => s.deviceId !== deviceId);
  store.getState().setDiscoveredStreamers(list);

  if (state.connectedStreamer?.deviceId === deviceId) {
    store.getState().displayError(GemaCastError.streamerTimeout());
    store.getState().patch({
      connectionHealth: 'lost',
      status: Status.Listening,
      connectedStreamer: null,
      isLoading: false,
    });
    store.getState().resetMetrics();
    tauriBridge.killPlayback().catch(swallow);
  }
}

export function handleForceDisconnect(forgetStreamer: boolean = true) {
  tauriBridge.stopMicrophoneToPc().catch(swallow);
  const state = store.getState();
  if (
    state.status === Status.Listening ||
    state.status === Status.Idle ||
    state.status === Status.Connecting
  ) {
    if (state.isLoading) store.getState().patch({ isLoading: false });
    return;
  }

  store.getState().patch({
    connectedStreamer: null,
    lastConnectedStreamer: forgetStreamer ? null : state.lastConnectedStreamer,
    status: Status.Listening,
    connectionHealth: 'ok',
    reconnectAttempts: 0,
    isLoading: false,
    isSuspended: !forgetStreamer,
  });
  store.getState().resetMetrics();
  tauriBridge.notifyStreamingStopped().catch(swallow);
  tauriBridge.killPlayback().catch(swallow);
}

export async function reconnectOnAppOpen() {
  const state = store.getState();
  if (!state.settings.autoReconnect) return;
  if (state.status !== Status.Listening && state.status !== Status.Idle) return;

  const streamer = loadLastStreamer();
  const mode = loadLastMode();
  if (!streamer || !mode) return;

  const modes = await tauriBridge.getConnectionStatus().catch(() => state.availableModes);
  if (!modes[mode]) return;

  store.getState().patch({
    lastConnectedStreamer: streamer,
    lastConnectedMode: mode,
    isSuspended: false,
  });

  if (mode !== state.settings.mode) {
    store.getState().updateSettings({ mode });
    return;
  }

  const onList = state.discoveredStreamers.find((s) => s.deviceId === streamer.deviceId);
  if (onList) await connectToStreamer(onList);
}

export async function handleLinkLost() {
  const state = store.getState();
  if (
    state.status === Status.Listening ||
    state.status === Status.Idle ||
    state.status === Status.Connecting
  ) {
    if (state.isLoading) store.getState().patch({ isLoading: false });
    return;
  }

  const streamer = state.connectedStreamer ?? state.lastConnectedStreamer;

  store.getState().patch({
    connectedStreamer: null,
    lastConnectedStreamer: streamer,
    status: Status.Listening,
    connectionHealth: 'lost',
    reconnectAttempts: 0,
    isLoading: false,
    isSuspended: true,
  });
  store.getState().resetMetrics();

  await tauriBridge.notifyStreamingStopped().catch(swallow);
  await tauriBridge.killPlayback().catch(swallow);

  if (!streamer) return;

  const ip = streamer.addr.split(':')[0];
  await tauriBridge
    .startLinkRecovery({ ip, deviceId: state.deviceInfo.deviceId })
    .catch((e) => console.warn('Failed to start link recovery:', e));
}

export async function handleLinkRecovered(deviceRegistered: boolean | null) {
  const state = store.getState();
  if (state.status === Status.Connected || state.status === Status.Connecting) return;

  const streamer = state.lastConnectedStreamer;
  if (!streamer) return;

  console.info(`Link recovered (PC still had us registered: ${deviceRegistered})`);
  toast.getState().show('info', '网络连接已恢复 — 正在重新连接');
  await connectToStreamer(streamer);
}

export function handleLinkRecoveryGaveUp() {
  store.getState().patch({ connectionHealth: 'lost' });
  toast.getState().show('warning', '无法连接到电脑 — 点击以重试');
}

export async function changeAudioSource(source: AudioSource): Promise<Result<true, GemaCastError>> {
  const state = store.getState();
  const streamer = state.connectedStreamer;
  if (!streamer) return err(GemaCastError.from('No streamer connected'));

  try {
    const ip = streamer.addr.split(':')[0];
    await tauriBridge.changeAudioSource({
      ip,
      deviceId: state.deviceInfo.deviceId,
      source,
    });
    store.getState().setCurrentAudioSource(source);
    toast.getState().show('success', '音源已切换');
    return ok(true);
  } catch (e) {
    console.error('Failed to change source:', e);
    return err(GemaCastError.from(e));
  }
}

export function killPlayback() {
  tauriBridge.killPlayback().catch(swallow);
}

export function useConnection() {
  return {
    connectToStreamer,
    disconnect,
    handleStreamerTimeout,
    handleForceDisconnect,
    handleLinkLost,
    handleLinkRecovered,
    changeAudioSource,
    killPlayback,
    fetchProcessList,
  };
}

async function fetchAudioSources(streamer: DiscoveredStreamer) {
  try {
    const ip = streamer.addr.split(':')[0];
    const result = await tauriBridge.getAudioSources({ ip });
    store.getState().patch({
      audioSources: result[0],
      streamerCapabilities: result[1],
    });
  } catch (e) {
    console.warn('Failed to fetch audio sources:', e);
    store.getState().patch({
      audioSources: [{ type: 'desktop' }],
      streamerCapabilities: { supportsProcessCapture: false, supportsVolumeSync: false },
    });
  }
}

export async function fetchProcessList(streamer: DiscoveredStreamer) {
  try {
    const ip = streamer.addr.split(':')[0];
    const processes = await tauriBridge.getProcessList({ ip });
    store.getState().setProcessList(processes);
  } catch (e) {
    console.warn('Failed to fetch process list:', e);
    store.getState().setProcessList([]);
  }
}
