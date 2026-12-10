"use client";

import * as React from "react";
import { motion } from "motion/react";
import { cn } from "@/lib/utils";

const spring = { type: "spring", stiffness: 420, damping: 36 } as const;

export function UserMessage({ children, long }: { children: React.ReactNode; long?: boolean }) {
  const [expanded, setExpanded] = React.useState(false);
  return (
    <motion.div initial={{ opacity: 0, y: 8 }} animate={{ opacity: 1, y: 0 }} transition={spring} className="flex justify-end">
      <div className="max-w-[min(84%,560px)] rounded-2xl rounded-br-md border border-white/[0.07] bg-white/[0.05] px-4 py-2.5 text-[14px] leading-relaxed shadow-[inset_0_1px_0_rgb(255_255_255/0.03)]">
        <p className={cn(long && !expanded && "line-clamp-3")}>{children}</p>
        {long && (
          <button onClick={() => setExpanded((v) => !v)} className="mt-1 text-[12px] text-faint transition-colors hover:text-muted-foreground">
            {expanded ? "Show less" : "Show full message"}
          </button>
        )}
      </div>
    </motion.div>
  );
}

export function AssistantProse({ children }: { children: React.ReactNode }) {
  return (
    <div className="space-y-3 text-[14px] leading-[1.65] text-foreground/88 [&_code]:rounded-[5px] [&_code]:border [&_code]:border-white/[0.07] [&_code]:bg-white/[0.04] [&_code]:px-1.5 [&_code]:py-px [&_code]:font-mono [&_code]:text-[12px] [&_code]:text-[oklch(0.83_0.08_275)] [&_h4]:pt-1 [&_h4]:text-[13.5px] [&_h4]:font-semibold [&_h4]:text-foreground [&_li]:pl-1 [&_ul]:list-disc [&_ul]:space-y-1.5 [&_ul]:pl-5 [&_ul]:marker:text-faint">
      {children}
    </div>
  );
}
