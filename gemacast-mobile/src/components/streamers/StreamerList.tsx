import { useEffect, useRef, useState } from 'react';
import { Mic } from 'lucide-react';
import { useAppStore } from '../../stores/app-store';
import { ConnectionMode, Status } from '../../core/types';
import type { AudioSource, DiscoveredStreamer, MicrophoneStatus } from '../../core/types';
import { tauriBridge } from '../../core/tauri-bridge';
import { connectToStreamer, disconnect, changeAudioSource } from '../../hooks/use-connection';
import { refreshStreamers } from '../../hooks/use-discovery';
import { startPlayback, stopPlayback } from '../../hooks/use-audio';
import { usePullToRefresh } from '../../hooks/use-pull-to-refresh';
import { StreamerCard } from './StreamerCard';
import { EmptyState } from './EmptyState';
import { PullToRefreshIndicator } from './PullToRefreshIndicator';

const PULL_THRESHOLD = 64;

const INACTIVE_MIC_STATUS: MicrophoneStatus = {
  active: false,
  muted: false,
  inputLevel: 0,
  deviceId: null,
  deviceName: null,
  mode: null,
  ip: null,
};

function isMicrophoneStatus(value: unknown): value is MicrophoneStatus {
  return typeof value === 'object' && value !== null && 'active' in value && typeof value.active === 'boolean';
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function StreamerList() {
  const streamers = useAppStore((s) => s.discoveredStreamers);
  const status = useAppStore((s) => s.status);
  const connectedStreamer = useAppStore((s) => s.connectedStreamer);
  const connectingStreamerId = useAppStore((s) => s.connectingStreamerId);
  const isLoading = useAppStore((s) => s.isLoading);
  const audioSources = useAppStore((s) => s.audioSources);
  const processList = useAppStore((s) => s.processList);
  const streamerCapabilities = useAppStore((s) => s.streamerCapabilities);
  const currentAudioSource = useAppStore((s) => s.currentAudioSource);

  const [micStatus, setMicStatus] = useState<MicrophoneStatus>(INACTIVE_MIC_STATUS);
  const [micStarting, setMicStarting] = useState(false);
  const [micStopping, setMicStopping] = useState(false);
  const [micError, setMicError] = useState<string | null>(null);
  const micBusy = micStarting || micStopping;
  const activeRequestIdRef = useRef(0);
  const sessionEpochRef = useRef(0);
  const stopInFlightRef = useRef<Promise<void> | null>(null);
  const micStoppingRef = useRef(false);

  // Keep the microphone state in sync with the backend for as long as the
  // screen is visible. The backend can briefly report inactive while a
  // session is being replaced (foreground recovery, reconnect), so the poll
  // must never stop just because one sample said inactive.
  useEffect(() => {
    let timer: ReturnType<typeof setInterval> | null = null;

    const poll = () => {
      if (micStoppingRef.current) return;
      const requestId = ++activeRequestIdRef.current;
      tauriBridge
        .getMicrophoneStatus()
        .then((current) => {
          if (requestId !== activeRequestIdRef.current) return;
          if (isMicrophoneStatus(current)) {
            setMicStatus(current);
          }
        })
        .catch(() => {});
    };

    const startPolling = () => {
      if (timer !== null) return;
      poll();
      timer = setInterval(poll, 300);
    };
    const stopPolling = () => {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    };
    const handleVisibility = () => {
      if (document.visibilityState === 'hidden') {
        stopPolling();
      } else {
        startPolling();
      }
    };

    if (document.visibilityState !== 'hidden') {
      startPolling();
    }
    document.addEventListener('visibilitychange', handleVisibility);
    return () => {
      stopPolling();
      document.removeEventListener('visibilitychange', handleVisibility);
    };
  }, []);

  const isListening = [
    Status.Listening,
    Status.Connecting,
    Status.Reconnecting,
    Status.Connected,
    Status.Playing,
    Status.Paused,
  ].includes(status);

  const isEmpty = streamers.length === 0 && isListening;

  const sortedStreamers = [...streamers].sort((a, b) => {
    const aConnected = connectedStreamer?.deviceId === a.deviceId;
    const bConnected = connectedStreamer?.deviceId === b.deviceId;
    if (aConnected && !bConnected) return -1;
    if (!aConnected && bConnected) return 1;
    return 0;
  });

  const handleToggle = async (streamer: DiscoveredStreamer, isConnected: boolean) => {
    if (isConnected) {
      await disconnect();
      // Remove manual streamers from list on disconnect
      if (streamer.deviceId.startsWith('manual-')) {
        const state = useAppStore.getState();
        const newList = state.discoveredStreamers.filter((s) => s.deviceId !== streamer.deviceId);
        state.setDiscoveredStreamers(newList);
      }
    } else {
      if (connectedStreamer) await disconnect();
      await connectToStreamer(streamer);
    }
  };

  const handlePlayPcSound = async (streamer: DiscoveredStreamer, isConnected: boolean) => {
    if (micStarting) return;
    await handleToggle(streamer, isConnected);
  };

  const handleStartMicrophone = async (streamer: DiscoveredStreamer) => {
    if (micStarting) return;
    // Let a pending stop finish first so a quick re-tap still starts a fresh
    // microphone session instead of being silently ignored.
    if (stopInFlightRef.current) {
      await stopInFlightRef.current.catch(() => {});
    }
    if (micStarting) return;
    setMicStarting(true);
    setMicError(null);
    try {
      const ip = streamer.addr.split(':')[0];
      const mode = streamer.addr.startsWith('127.0.0.1')
        ? ConnectionMode.Adb
        : useAppStore.getState().settings.mode;
      const deviceInfo = useAppStore.getState().deviceInfo;
      await tauriBridge.startMicrophoneToPc({
        ip,
        deviceId: deviceInfo.deviceId,
        deviceName: deviceInfo.deviceName,
        mode,
      });
      const requestId = ++activeRequestIdRef.current;
      const epoch = ++sessionEpochRef.current;
      const current = await tauriBridge.getMicrophoneStatus().catch(() => null);
      if (requestId !== activeRequestIdRef.current) return;
      if (isMicrophoneStatus(current)) {
        setMicStatus(current);
        sessionEpochRef.current = epoch;
      } else {
        setMicStatus({
          active: true,
          muted: false,
          inputLevel: 0,
          deviceId: null,
          deviceName: streamer.deviceName,
          mode,
          ip,
        });
      }
    } catch (e) {
      ++activeRequestIdRef.current;
      ++sessionEpochRef.current;
      setMicStatus(INACTIVE_MIC_STATUS);
      setMicError(errorMessage(e));
    } finally {
      setMicStarting(false);
    }
  };

  const handleToggleMicMute = async () => {
    if (micBusy || !micStatus.active) return;
    const epoch = sessionEpochRef.current;
    const nextMuted = !micStatus.muted;
    setMicStatus((prev) => ({ ...prev, muted: nextMuted }));
    try {
      await tauriBridge.setMicrophoneMuted({ muted: nextMuted });
      const requestId = ++activeRequestIdRef.current;
      const current = await tauriBridge.getMicrophoneStatus().catch(() => null);
      if (epoch !== sessionEpochRef.current || requestId !== activeRequestIdRef.current) return;
      if (isMicrophoneStatus(current)) {
        setMicStatus((prev) => ({ ...prev, muted: current.muted }));
      }
    } catch (e) {
      if (epoch !== sessionEpochRef.current) return;
      setMicStatus((prev) => ({ ...prev, muted: !nextMuted }));
      setMicError(errorMessage(e));
    }
  };

  const handleStopMicrophone = async () => {
    if (micBusy) return;
    setMicStopping(true);
    micStoppingRef.current = true;
    // Invalidate all in-flight polling and mute responses immediately.
    ++activeRequestIdRef.current;
    ++sessionEpochRef.current;
    setMicStatus(INACTIVE_MIC_STATUS);
    const task = (async () => {
      try {
        await tauriBridge.stopMicrophoneToPc();
        setMicError(null);
      } catch (e) {
        setMicError(errorMessage(e));
      } finally {
        micStoppingRef.current = false;
        setMicStopping(false);
      }
    })();
    stopInFlightRef.current = task;
    try {
      await task;
    } finally {
      stopInFlightRef.current = null;
    }
  };

  const handlePlayPause = async () => {
    const currentStatus = useAppStore.getState().status;
    if (currentStatus === Status.Playing || currentStatus === Status.Connected) {
      await stopPlayback();
    } else if (currentStatus === Status.Paused) {
      await startPlayback();
    }
  };

  const handleSourceChange = (source: AudioSource) => {
    changeAudioSource(source);
  };

  const {
    ref: scrollRef,
    pull,
    refreshing,
  } = usePullToRefresh<HTMLDivElement>({
    onRefresh: () => refreshStreamers().then(() => {}),
    threshold: PULL_THRESHOLD,
  });

  const clampedLevel = Math.min(1, Math.max(0, micStatus.inputLevel || 0));

  return (
    <section className="relative flex-1 min-h-0 flex flex-col overflow-hidden">
      <PullToRefreshIndicator pull={pull} refreshing={refreshing} threshold={PULL_THRESHOLD} />

      {micError && (
        <div role="alert" className="surface-card mb-2 rounded-2xl px-4 py-2.5 text-xs font-medium text-destructive">
          {micError}
        </div>
      )}

      {micStatus.active && (
        <div
          role="region"
          aria-label="手机麦克风状态"
          className="surface-card relative mb-3 flex flex-col gap-3 rounded-3xl p-4.5 animate-[fade-in_250ms_ease-out]"
        >
          <div className="flex items-center justify-between gap-3">
            <div className="flex min-w-0 items-center gap-2.5">
              <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-2xl border border-primary/35 bg-primary/15 text-primary backdrop-blur-md">
                <Mic className="h-4 w-4" />
              </span>
              <div className="min-w-0">
                <p className="truncate text-sm font-bold text-foreground">手机麦克风已连接</p>
                <p className="truncate text-xs text-muted-foreground">
                  {micStatus.deviceName ?? micStatus.ip ?? '电脑'} · {micStatus.mode ?? 'wifi'}
                </p>
              </div>
            </div>
            <span className="relative flex h-2 w-2 shrink-0" title="采集中">
              <span className="animate-ping absolute inline-flex h-full w-full rounded-full bg-status-ok opacity-75" />
              <span className="relative inline-flex rounded-full h-2 w-2 bg-status-ok" />
            </span>
          </div>

          <div className="flex items-center gap-2.5">
            <progress
              aria-label="麦克风输入电平"
              value={clampedLevel}
              max={1}
              className="h-2 flex-1 overflow-hidden rounded-full"
            />
            <span className="w-10 text-right text-xs font-mono font-semibold text-muted-foreground">
              {Math.round(clampedLevel * 100)}%
            </span>
          </div>

          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={micStopping}
              onClick={handleToggleMicMute}
              className="inline-flex flex-1 items-center justify-center rounded-full border border-white/60 bg-white/50 px-3.5 py-2 text-xs font-semibold text-foreground backdrop-blur-md transition-all duration-200 hover:bg-primary/15 active:scale-[0.97] disabled:opacity-40 dark:border-white/15 dark:bg-white/[0.06]"
            >
              {micStatus.muted ? '取消静音' : '静音'}
            </button>
            <button
              type="button"
              disabled={micBusy}
              onClick={handleStopMicrophone}
              className="inline-flex flex-1 items-center justify-center rounded-full border border-destructive/40 bg-destructive/15 px-3.5 py-2 text-xs font-semibold text-destructive backdrop-blur-md transition-all duration-200 hover:bg-destructive hover:text-destructive-foreground active:scale-[0.97] disabled:opacity-40"
            >
              停止麦克风
            </button>
          </div>
        </div>
      )}

      <div
        ref={scrollRef}
        className="flex-1 min-h-0 overflow-y-auto overscroll-contain hide-scrollbar"
      >
        <div
          style={{
            transform: `translateY(${refreshing ? PULL_THRESHOLD : pull}px)`,
            transition: pull > 0 || refreshing ? 'none' : 'transform 200ms ease',
          }}
        >
          {isEmpty && <EmptyState />}

          <ul className="flex flex-col gap-3.5 pb-8 min-h-80" aria-label="已发现的电脑设备">
            {sortedStreamers.map((streamer) => {
              const isConnected = connectedStreamer?.deviceId === streamer.deviceId;
              const isConnecting =
                status === Status.Connecting && connectingStreamerId === streamer.deviceId;
              const isPlaying =
                isConnected && (status === Status.Playing || status === Status.Connected);

              return (
                <StreamerCard
                  key={streamer.deviceId}
                  streamer={streamer}
                  isConnected={isConnected}
                  isConnecting={isConnecting}
                  isPlaying={isPlaying}
                  isLoading={isLoading && (isConnected || isConnecting)}
                  isDisabled={isLoading || status === Status.Connecting}
                  audioSources={isConnected ? audioSources : []}
                  processList={isConnected ? processList : []}
                  streamerCapabilities={isConnected ? streamerCapabilities : null}
                  currentSource={isConnected ? currentAudioSource : { type: 'desktop' }}
                  onToggle={() => handleToggle(streamer, isConnected)}
                  onPlayPause={handlePlayPause}
                  onSourceChange={handleSourceChange}
                  onPlayPcSound={() => handlePlayPcSound(streamer, isConnected)}
                  onStartMicrophone={() => handleStartMicrophone(streamer)}
                  microphoneBusy={micStarting}
                />
              );
            })}
          </ul>
        </div>
      </div>
    </section>
  );
}
