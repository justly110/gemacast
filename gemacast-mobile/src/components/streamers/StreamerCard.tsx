import { Monitor, Usb, Play, Pause } from 'lucide-react';
import { triggerHaptic } from '../../core/haptics';
import type {
  AudioSource,
  DiscoveredStreamer,
  ProcessInfo,
  StreamerCapabilities,
} from '../../core/types';
import { ProcessSelect } from './ProcessSelect';

type StreamerCardProps = {
  streamer: DiscoveredStreamer;
  isConnected: boolean;
  isConnecting: boolean;
  isPlaying: boolean;
  isLoading: boolean;
  isDisabled: boolean;
  audioSources: AudioSource[];
  processList: ProcessInfo[];
  streamerCapabilities: StreamerCapabilities | null;
  currentSource: AudioSource;
  onToggle: () => void;
  onPlayPause: () => void;
  onSourceChange: (source: AudioSource) => void;
  onPlayPcSound?: () => void;
  onStartMicrophone?: () => void;
  microphoneBusy?: boolean;
};

export function StreamerCard({
  streamer,
  isConnected,
  isConnecting,
  isPlaying,
  isLoading,
  isDisabled,
  audioSources,
  processList,
  streamerCapabilities,
  currentSource,
  onToggle,
  onPlayPause,
  onSourceChange,
  onPlayPcSound,
  onStartMicrophone,
  microphoneBusy = false,
}: StreamerCardProps) {
  const isAdb = streamer.addr.startsWith('127.0.0.1');
  const showLoading = isLoading && (isConnected || isConnecting);
  const hasSource = isConnected && (audioSources.length > 0 || processList.length > 0);
  const showDirections = Boolean(onPlayPcSound && onStartMicrophone);

  return (
    <li
      className={`
        surface-card relative flex items-center justify-between gap-4 rounded-3xl
        p-4.5 transition-all duration-300 animate-[fade-in_250ms_ease-out]
        ${hasSource || showDirections ? 'flex-wrap' : ''}
        ${
          isConnected
            ? 'z-10 border-primary/50 shadow-[0_12px_36px_-6px_rgba(2,132,199,0.28)] dark:shadow-[0_12px_40px_-6px_rgba(56,189,248,0.3)]'
            : 'z-0 hover:border-primary/40'
        }
      `}
    >
      {/* 顶部液态高光微细反光条 */}
      <div
        className={`pointer-events-none absolute inset-x-4 top-0 h-[1px] transition-opacity duration-300 ${
          isConnected
            ? 'bg-gradient-to-r from-transparent via-primary/70 to-transparent opacity-100'
            : 'bg-gradient-to-r from-transparent via-white/70 to-transparent opacity-60 dark:via-white/25'
        }`}
      />

      <div
        className={`flex items-center gap-3.5 overflow-hidden ${hasSource ? 'min-w-0 flex-1' : 'min-w-0'}`}
      >
        <div
          className={`
            flex h-11.5 w-11.5 shrink-0 items-center justify-center rounded-2xl border backdrop-blur-md transition-all duration-300
            ${
              isConnected
                ? 'border-primary/40 bg-primary/15 text-primary shadow-[0_0_18px_rgba(2,132,199,0.28),inset_0_1px_0_rgba(255,255,255,0.45)] dark:shadow-[0_0_22px_rgba(56,189,248,0.32),inset_0_1px_0_rgba(255,255,255,0.2)]'
                : 'border-white/55 dark:border-white/10 bg-white/45 dark:bg-white/[0.06] text-muted-foreground shadow-[inset_0_1px_0_rgba(255,255,255,0.5)] dark:shadow-[inset_0_1px_0_rgba(255,255,255,0.12)]'
            }
          `}
        >
          {isAdb ? <Usb className="h-5 w-5" /> : <Monitor className="h-5 w-5" />}
        </div>

        <div className="flex min-w-0 flex-col gap-0.5">
          <div className="flex items-center gap-1.5 overflow-hidden">
            <p className="truncate text-[15px] font-bold tracking-tight text-foreground">
              {streamer.deviceName}
            </p>
            {isConnected && (
              <span className="relative flex h-2 w-2 shrink-0" title="已连接此电脑（正在播放电脑声音）">
                <span className="animate-ping absolute inline-flex h-full w-full rounded-full bg-status-ok opacity-75" />
                <span className="relative inline-flex rounded-full h-2 w-2 bg-status-ok" />
              </span>
            )}
          </div>
          <div className="flex items-center gap-1.5">
            <span
              className={`h-1.5 w-1.5 rounded-full ${
                isConnected
                  ? 'bg-status-ok shadow-[0_0_6px_var(--color-status-ok)]'
                  : 'bg-muted-foreground/40'
              }`}
            />
            <p className="truncate text-xs font-mono font-medium text-muted-foreground">
              {isAdb ? 'ADB (USB 调试)' : streamer.addr.split(':')[0]}
            </p>
          </div>
        </div>
      </div>

      <div className="flex shrink-0 items-center gap-2">
        <button
          type="button"
          disabled={isDisabled}
          className={`
            relative inline-flex shrink-0 items-center justify-center whitespace-nowrap rounded-full border px-4.5 py-2 text-xs font-bold transition-all duration-200 active:scale-[0.96]
            ${showLoading ? 'pointer-events-none' : ''}
            ${isDisabled && !showLoading ? 'opacity-40 pointer-events-none' : ''}
            ${
              isConnected
                ? 'border-destructive/40 bg-destructive/15 text-destructive backdrop-blur-md hover:bg-destructive hover:text-destructive-foreground shadow-[0_4px_14px_rgba(239,68,68,0.18),inset_0_1px_0_rgba(255,255,255,0.3)]'
                : 'border-white/70 dark:border-white/15 bg-white/65 dark:bg-white/[0.08] text-foreground backdrop-blur-md hover:border-primary/50 hover:bg-primary hover:text-primary-foreground shadow-[0_4px_12px_rgba(15,23,42,0.06),inset_0_1px_0_rgba(255,255,255,0.7)] dark:shadow-[0_4px_12px_rgba(0,0,0,0.25),inset_0_1px_0_rgba(255,255,255,0.16)]'
            }
          `}
          onClick={() => {
            triggerHaptic('medium');
            onToggle();
          }}
          aria-label={`${isConnected ? '断开与' : '连接至'} ${streamer.deviceName}的电脑声音播放`}
        >
          <span
            className={`transition-opacity duration-150 ${showLoading ? 'opacity-0' : 'opacity-100'}`}
          >
            {isConnected ? '断开' : '连接'}
          </span>
          {showLoading && (
            <span className="absolute left-1/2 top-1/2 inline-block h-3.5 w-3.5 -translate-x-1/2 -translate-y-1/2 animate-spin rounded-full border-[1.5px] border-current border-t-transparent" />
          )}
        </button>

        {isConnected && (
          <button
            type="button"
            disabled={isDisabled}
            className="inline-flex h-8.5 w-8.5 shrink-0 items-center justify-center rounded-full border border-primary/35 bg-primary/15 text-primary backdrop-blur-md transition-all duration-200 hover:bg-primary hover:text-primary-foreground active:scale-[0.94] shadow-[0_4px_14px_rgba(2,132,199,0.22),inset_0_1px_0_rgba(255,255,255,0.4)]"
            onClick={() => {
              triggerHaptic('light');
              onPlayPause();
            }}
            aria-label={
              isPlaying ? `暂停 ${streamer.deviceName}` : `继续 ${streamer.deviceName}`
            }
          >
            {isPlaying ? <Pause className="h-4 w-4" /> : <Play className="h-4 w-4" />}
          </button>
        )}
      </div>

      {showDirections && (
        <div className="flex w-full basis-full flex-col gap-1.5 border-t border-white/35 pt-3 dark:border-white/10">
          <p className="text-[11px] font-medium text-muted-foreground">独立音频方向（与上方播放连接互不干扰）</p>
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={isDisabled || microphoneBusy}
              onClick={() => {
                triggerHaptic('light');
                onPlayPcSound?.();
              }}
              className="inline-flex flex-1 items-center justify-center rounded-full border border-white/60 bg-white/45 px-3 py-2 text-xs font-semibold text-foreground backdrop-blur-md transition-all duration-200 hover:bg-primary/15 active:scale-[0.97] disabled:opacity-40 dark:border-white/15 dark:bg-white/[0.06]"
            >
              播放电脑声音
            </button>
            <button
              type="button"
              disabled={isDisabled || microphoneBusy}
              onClick={() => {
                triggerHaptic('light');
                onStartMicrophone?.();
              }}
              className="inline-flex flex-1 items-center justify-center rounded-full border border-primary/35 bg-primary/15 px-3 py-2 text-xs font-semibold text-primary backdrop-blur-md transition-all duration-200 hover:bg-primary/25 active:scale-[0.97] disabled:opacity-40"
            >
              手机作为麦克风
            </button>
          </div>
        </div>
      )}

      {hasSource && (
        <ProcessSelect
          audioSources={audioSources}
          processList={processList}
          currentSource={currentSource}
          onSourceChange={onSourceChange}
          streamer={streamer}
          supportsProcessCapture={streamerCapabilities?.supportsProcessCapture ?? true}
        />
      )}
    </li>
  );
}
