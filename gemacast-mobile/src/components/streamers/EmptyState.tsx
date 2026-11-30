import { Radio } from 'lucide-react';

export function EmptyState() {
  return (
    <div className="flex flex-col items-center justify-center gap-4 px-6 py-12 text-center animate-[fade-in_300ms_ease-out]">
      {/* 液态玻璃声学雷达脉冲圆环 */}
      <div className="relative flex h-18 w-18 items-center justify-center">
        <div className="absolute inset-0 rounded-full border border-primary/25 bg-primary/10 animate-[scan-radar_2.5s_cubic-bezier(0.25,1,0.5,1)_infinite]" />
        <div className="absolute inset-1.5 rounded-full border border-primary/30 bg-primary/5 animate-[scan-radar_2.5s_cubic-bezier(0.25,1,0.5,1)_infinite_0.8s]" />
        <div className="surface-card relative flex h-13 w-13 items-center justify-center rounded-full text-primary shadow-[0_0_24px_rgba(2,132,199,0.28)] dark:shadow-[0_0_28px_rgba(56,189,248,0.35)]">
          <Radio className="h-5.5 w-5.5 animate-pulse" />
        </div>
      </div>

      <div className="flex flex-col gap-1 max-w-xs">
        <p className="m-0 text-[0.95rem] font-bold text-foreground tracking-tight">
          正在扫描局域网中的电脑…
        </p>
        <p className="m-0 text-xs font-medium text-muted-foreground leading-relaxed">
          请确保电脑端已运行 Gemacast，并处于相同 Wi-Fi 或已连接 USB 线缆
        </p>
      </div>
    </div>
  );
}
