import { cn } from "@/lib/utils";

export function Kbd({ children, className }: { children: React.ReactNode; className?: string }) {
  return (
    <kbd
      className={cn(
        "inline-flex h-[18px] min-w-[18px] items-center justify-center rounded-[5px] border border-white/[0.09] bg-white/[0.03] px-1 font-mono text-[10.5px] font-medium text-faint",
        className,
      )}
    >
      {children}
    </kbd>
  );
}
