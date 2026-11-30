import { useState, useRef, useEffect } from 'react';
import { Volume2, VolumeX, RotateCcw } from 'lucide-react';
import { useSettings } from '../../hooks/use-settings';
import { triggerHaptic } from '../../core/haptics';

const MIN_DB = -24;
const MAX_DB = 12;
const STEP = 0.5;
const DEBOUNCE_MS = 80;

function formatDb(db: number): string {
  if (db === 0) return '±0.0 dB';
  const sign = db > 0 ? '+' : '';
  return `${sign}${db.toFixed(1)} dB`;
}

export function QuickAudioControl() {
  const { settings, update } = useSettings();
  const [localDb, setLocalDb] = useState(settings.gainDb);
  const [lastNonZeroDb, setLastNonZeroDb] = useState(settings.gainDb || 0);
  const [prevGainDb, setPrevGainDb] = useState(settings.gainDb);
  const debounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  if (prevGainDb !== settings.gainDb) {
    setPrevGainDb(settings.gainDb);
    setLocalDb(settings.gainDb);
    if (settings.gainDb > MIN_DB) {
      setLastNonZeroDb(settings.gainDb);
    }
  }

  useEffect(() => {
    return () => {
      if (debounceRef.current) clearTimeout(debounceRef.current);
    };
  }, []);

  const applyGain = (val: number) => {
    setLocalDb(val);
    if (val > MIN_DB) setLastNonZeroDb(val);

    if (debounceRef.current) clearTimeout(debounceRef.current);
    debounceRef.current = setTimeout(() => {
      update({ gainDb: val });
    }, DEBOUNCE_MS);
  };

  const isMuted = localDb <= MIN_DB;

  const toggleMute = () => {
    triggerHaptic('light');
    if (isMuted) {
      const restore = lastNonZeroDb > MIN_DB ? lastNonZeroDb : 0;
      applyGain(restore);
    } else {
      applyGain(MIN_DB);
    }
  };

  const handleReset = () => {
    triggerHaptic('light');
    applyGain(0);
  };

  return (
    <div
      className="mt-3.5 pt-3.5 border-t border-white/40 dark:border-white/[0.08] flex flex-col gap-2.5 animate-[fade-in_200ms_ease-out]"
      aria-label="快速音频控制"
    >
      <div className="flex items-center justify-between text-xs">
        <div className="flex items-center gap-2 font-medium text-foreground">
          <button
            type="button"
            onClick={toggleMute}
            className={`flex h-7.5 w-7.5 items-center justify-center rounded-full border backdrop-blur-md transition-all duration-200 active:scale-90 ${
              isMuted
                ? 'border-destructive/30 bg-destructive/15 text-destructive hover:bg-destructive/25'
                : 'border-primary/25 bg-primary/12 text-primary hover:bg-primary/20 shadow-[inset_0_1px_0_rgba(255,255,255,0.4)]'
            }`}
            aria-label={isMuted ? '取消静音' : '快速静音'}
            title={isMuted ? '取消静音' : '快速静音'}
          >
            {isMuted ? <VolumeX className="h-4 w-4" /> : <Volume2 className="h-4 w-4" />}
          </button>
          <span className="text-[11px] text-muted-foreground font-mono">
            {isMuted ? '已静音' : `增益: ${formatDb(localDb)}`}
          </span>
        </div>

        {localDb !== 0 && (
          <button
            type="button"
            onClick={handleReset}
            className="inline-flex items-center gap-1 rounded-full border border-white/50 dark:border-white/10 bg-white/45 dark:bg-white/[0.06] hover:bg-white/70 dark:hover:bg-white/12 px-2.5 py-0.5 text-[11px] font-mono text-muted-foreground hover:text-foreground transition-all active:scale-95"
            aria-label="重置增益为 0dB"
          >
            <RotateCcw className="h-3 w-3" />
            <span>0 dB</span>
          </button>
        )}
      </div>

      <div className="flex items-center gap-3 py-0.5">
        <input
          type="range"
          min={MIN_DB}
          max={MAX_DB}
          step={STEP}
          value={localDb}
          onChange={(e) => applyGain(parseFloat(e.target.value))}
          className="gain-slider w-full cursor-pointer"
          style={
            {
              '--zero-pos': `${((0 - MIN_DB) / (MAX_DB - MIN_DB)) * 100}%`,
            } as React.CSSProperties
          }
          aria-label="输出音量增益滑块"
        />
      </div>
    </div>
  );
}
