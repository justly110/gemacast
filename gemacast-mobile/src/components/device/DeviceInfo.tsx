import { useAppStore } from '../../stores/app-store';
import { Smartphone } from 'lucide-react';

export function DeviceInfo() {
  const deviceName = useAppStore((s) => s.deviceInfo.deviceName);
  const ip = useAppStore((s) => s.deviceInfo.ip);

  return (
    <section className="flex flex-col items-center gap-2 px-1 text-center animate-[fade-in_300ms_ease-out]">
      <div className="flex items-center justify-center gap-2.5 max-w-full">
        <div className="surface-card relative flex h-9 w-9 shrink-0 items-center justify-center rounded-2xl text-primary shadow-[0_6px_20px_-4px_rgba(2,132,199,0.28)] dark:shadow-[0_6px_22px_-4px_rgba(56,189,248,0.3)]">
          <Smartphone className="h-4.5 w-4.5" />
        </div>
        <span className="text-xl font-bold tracking-tight text-foreground truncate max-w-[270px] drop-shadow-[0_1px_1px_rgba(255,255,255,0.4)] dark:drop-shadow-none">
          {deviceName}
        </span>
      </div>

      <div className="surface-card relative inline-flex items-center gap-1.5 rounded-full px-3.5 py-1 text-xs font-mono font-medium text-muted-foreground">
        <span className="h-1.5 w-1.5 rounded-full bg-status-ok shadow-[0_0_8px_var(--color-status-ok)]" />
        <span>IP: {ip}</span>
      </div>
    </section>
  );
}
