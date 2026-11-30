import { useRef, useState } from 'react';
import { Radio, SlidersHorizontal } from 'lucide-react';
import { triggerHaptic } from '../../core/haptics';

export type TabId = 'home' | 'settings';

interface BottomNavProps {
  activeTab: TabId;
  onTabChange: (tab: TabId) => void;
}

export function BottomNav({ activeTab, onTabChange }: BottomNavProps) {
  const dockRef = useRef<HTMLDivElement>(null);
  const [dragProgress, setDragProgress] = useState<number | null>(null);
  const dragStateRef = useRef<{
    pointerId: number;
    startX: number;
    startProgress: number;
    moved: boolean;
    width: number;
  } | null>(null);

  const handleTab = (tab: TabId) => {
    if (tab === activeTab) return;
    triggerHaptic('light');
    onTabChange(tab);
  };

  const currentProgress = dragProgress ?? (activeTab === 'settings' ? 1 : 0);

  const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0 && e.pointerType === 'mouse') return;
    const rect = dockRef.current?.getBoundingClientRect();
    if (!rect || rect.width <= 0) return;
    dragStateRef.current = {
      pointerId: e.pointerId,
      startX: e.clientX,
      startProgress: activeTab === 'settings' ? 1 : 0,
      moved: false,
      width: rect.width / 2,
    };
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    const state = dragStateRef.current;
    if (!state || state.pointerId !== e.pointerId) return;
    const dx = e.clientX - state.startX;
    if (!state.moved && Math.abs(dx) > 6) {
      state.moved = true;
      dockRef.current?.setPointerCapture(e.pointerId);
    }
    if (state.moved) {
      const next = Math.max(0, Math.min(1, state.startProgress + dx / state.width));
      setDragProgress(next);
    }
  };

  const finishDrag = (e: React.PointerEvent<HTMLDivElement>) => {
    const state = dragStateRef.current;
    if (!state || state.pointerId !== e.pointerId) return;
    const wasMoved = state.moved;
    const finalProgress = dragProgress ?? state.startProgress;
    dragStateRef.current = null;
    setDragProgress(null);
    if (dockRef.current?.hasPointerCapture(e.pointerId)) {
      dockRef.current.releasePointerCapture(e.pointerId);
    }
    if (wasMoved) {
      const targetTab: TabId = finalProgress >= 0.5 ? 'settings' : 'home';
      if (targetTab !== activeTab) {
        triggerHaptic('light');
        onTabChange(targetTab);
      }
    }
  };

  return (
    <nav
      className="pointer-events-none fixed inset-x-0 bottom-0 z-40 flex justify-center px-5"
      aria-label="底部导航"
      style={{
        paddingBottom: 'max(0.875rem, calc(env(safe-area-inset-bottom, 0px) + 0.5rem))',
      }}
    >
      <div
        ref={dockRef}
        onPointerDown={handlePointerDown}
        onPointerMove={handlePointerMove}
        onPointerUp={finishDrag}
        onPointerCancel={finishDrag}
        className="liquid-dock pointer-events-auto relative grid w-[228px] touch-pan-y select-none grid-cols-2 items-center rounded-full p-1.5"
        role="tablist"
      >
        {/* 椭圆形液态玻璃水滴滑块 */}
        <div
          aria-hidden="true"
          className={`liquid-dock-pill pointer-events-none absolute top-1 bottom-1 left-1.5 w-[calc(50%-0.375rem)] rounded-full ${
            dragProgress !== null
              ? 'scale-[1.04] transition-transform duration-75'
              : 'transition-transform duration-350 ease-[cubic-bezier(0.32,1.18,0.52,1)]'
          }`}
          style={{
            transform: `translateX(${currentProgress * 100}%)`,
          }}
        >
          {/* 水滴顶部高光反光弧 */}
          <div className="pointer-events-none absolute inset-x-3 top-0.5 h-[2px] rounded-full bg-gradient-to-r from-transparent via-white/95 to-transparent dark:via-white/60" />
        </div>

        <button
          type="button"
          onClick={() => handleTab('home')}
          className={`relative z-10 flex h-11 flex-col items-center justify-center gap-0.5 rounded-full transition-all duration-200 active:scale-95 ${
            activeTab === 'home'
              ? 'text-primary'
              : 'text-muted-foreground hover:text-foreground'
          }`}
          aria-label="首页"
          aria-selected={activeTab === 'home'}
          role="tab"
        >
          <Radio
            className={`h-[19px] w-[19px] transition-transform duration-300 ${
              activeTab === 'home'
                ? 'scale-105 drop-shadow-[0_0_8px_rgba(2,132,199,0.35)] dark:drop-shadow-[0_0_10px_rgba(56,189,248,0.5)]'
                : ''
            }`}
            strokeWidth={activeTab === 'home' ? 2.25 : 1.9}
          />
          <span
            className={`text-[10.5px] tracking-tight leading-none ${
              activeTab === 'home' ? 'font-bold' : 'font-medium'
            }`}
          >
            首页
          </span>
        </button>

        <button
          type="button"
          onClick={() => handleTab('settings')}
          className={`relative z-10 flex h-11 flex-col items-center justify-center gap-0.5 rounded-full transition-all duration-200 active:scale-95 ${
            activeTab === 'settings'
              ? 'text-primary'
              : 'text-muted-foreground hover:text-foreground'
          }`}
          aria-label="设置"
          aria-selected={activeTab === 'settings'}
          role="tab"
        >
          <SlidersHorizontal
            className={`h-[19px] w-[19px] transition-transform duration-300 ${
              activeTab === 'settings'
                ? 'scale-105 drop-shadow-[0_0_8px_rgba(2,132,199,0.35)] dark:drop-shadow-[0_0_10px_rgba(56,189,248,0.5)]'
                : ''
            }`}
            strokeWidth={activeTab === 'settings' ? 2.25 : 1.9}
          />
          <span
            className={`text-[10.5px] tracking-tight leading-none ${
              activeTab === 'settings' ? 'font-bold' : 'font-medium'
            }`}
          >
            设置
          </span>
        </button>
      </div>
    </nav>
  );
}
