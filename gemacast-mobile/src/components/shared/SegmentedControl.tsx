type SegmentOption<T extends string = string> = {
  value: T;
  label: string;
  disabled?: boolean;
};

type SegmentedControlProps<T extends string = string> = {
  name: string;
  options: SegmentOption<T>[];
  value: T;
  onChange: (value: T) => void;
  size?: 'default' | 'mini';
};

export function SegmentedControl<T extends string = string>({
  name,
  options,
  value,
  onChange,
  size = 'default',
}: SegmentedControlProps<T>) {
  const isMini = size === 'mini';
  return (
    <div
      className={`
        flex items-center gap-1 overflow-hidden rounded-2xl border border-white/55 dark:border-white/[0.08] bg-white/40 dark:bg-white/[0.04] p-1 backdrop-blur-md
        ${isMini ? 'w-auto' : 'w-full'}
      `}
    >
      {options.map((option) => (
        <label
          key={option.value}
          className={`
            flex-1 cursor-pointer rounded-xl text-center font-bold tracking-tight transition-all duration-200 select-none
            ${isMini ? 'px-2.5 py-1 text-xs' : 'px-3 py-2 text-xs'}
            ${
              value === option.value
                ? 'bg-primary text-primary-foreground shadow-[0_2px_10px_rgba(2,132,199,0.28)]'
                : 'text-muted-foreground hover:bg-white/45 dark:hover:bg-white/[0.06] hover:text-foreground'
            }
            ${option.disabled ? 'pointer-events-none opacity-30 grayscale' : ''}
          `}
        >
          <input
            type="radio"
            name={name}
            value={option.value}
            checked={value === option.value}
            disabled={option.disabled}
            className="sr-only"
            onChange={() => onChange(option.value)}
          />
          {option.label}
        </label>
      ))}
    </div>
  );
}
