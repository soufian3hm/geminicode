"use client";

import * as React from "react";
import { AnimatePresence, motion } from "motion/react";
import { ArrowLeft, ArrowRight, Bot, Globe, Lock, RotateCw, X } from "lucide-react";
import { toast } from "sonner";
import { cn } from "@/lib/utils";
import { api } from "@/lib/api";
import { useStore } from "@/lib/store";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";

const spring = { type: "spring", stiffness: 420, damping: 34 } as const;

/**
 * The page itself is a native browser view drawn by the desktop app. This component draws the
 * chrome around it and tells the app the exact rectangle to fill. `covered` hides the native view
 * while a dialog or menu sits on top of it (native views always paint above web content).
 */
export function BrowserPane({ onClose, covered }: { onClose: () => void; covered: boolean }) {
  const { dev, agentDriving } = useStore();
  const viewport = React.useRef<HTMLDivElement>(null);
  const [draft, setDraft] = React.useState("");
  const [editing, setEditing] = React.useState(false);
  const shown = dev.url && dev.url !== "about:blank" ? dev.url : "";
  const address = editing ? draft : shown;
  const setAddress = setDraft;

  const visibleUrl = shown;
  /* keep the native view glued to the viewport box */
  React.useEffect(() => {
    const el = viewport.current;
    if (!el || !dev.available) return;
    let last = "";
    let raf = 0;
    const report = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => {
        const r = el.getBoundingClientRect();
        const rect: [number, number, number, number] = covered || !visibleUrl ? [0, 0, 0, 0] : [Math.round(r.left), Math.round(r.top), Math.round(r.width), Math.round(r.height)];
        const key = rect.join(",");
        if (key === last) return;
        last = key;
        api.dev("rect", { rect }).catch(() => {});
      });
    };
    report();
    const ro = new ResizeObserver(report);
    ro.observe(el);
    window.addEventListener("resize", report);
    // the pane slides in with a spring; re-measure while it settles
    const settle = [120, 260, 420, 700].map((ms) => setTimeout(report, ms));
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", report);
      settle.forEach(clearTimeout);
      cancelAnimationFrame(raf);
    };
  }, [covered, dev.available, visibleUrl]);

  const go = (e: React.FormEvent) => {
    e.preventDefault();
    const url = address.trim();
    if (!url) return;
    setEditing(false);
    (document.activeElement as HTMLElement | null)?.blur();
    api.dev("navigate", { url }).catch((err) => toast.error(String(err)));
  };
  const act = (a: string) => () => api.dev(a).catch((err) => toast.error(String(err)));
  const secure = shown.startsWith("https://");

  return (
    <div className="flex h-full min-w-0 flex-col bg-sidebar">
      {/* address row */}
      <form onSubmit={go} className="flex h-13 shrink-0 items-center gap-1 border-b border-white/[0.06] px-2">
        <button type="button" onClick={act("back")} className="icon-btn" aria-label="Back">
          <ArrowLeft className="size-4" />
        </button>
        <button type="button" onClick={act("forward")} className="icon-btn" aria-label="Forward">
          <ArrowRight className="size-4" />
        </button>
        <button type="button" onClick={act("reload")} className="icon-btn" aria-label="Reload">
          <RotateCw className={cn("size-3.5", dev.loading && "animate-spin")} />
        </button>
        <label className="ml-1 flex h-7 min-w-0 flex-1 items-center gap-2 rounded-md border border-white/[0.07] bg-black/25 px-2.5 transition-colors focus-within:border-brand/40">
          {secure ? <Lock className="size-3 shrink-0 text-faint" /> : <Globe className="size-3 shrink-0 text-faint" />}
          <input
            value={address}
            onChange={(e) => setAddress(e.target.value)}
            onFocus={(e) => {
              setDraft(shown);
              setEditing(true);
              e.currentTarget.select();
            }}
            onBlur={() => setEditing(false)}
            placeholder="Type an address or localhost:3000"
            spellCheck={false}
            className="min-w-0 flex-1 bg-transparent font-mono text-[12px] text-foreground/90 placeholder:font-sans placeholder:text-faint focus:outline-none"
          />
        </label>
        <AnimatePresence>
          {agentDriving && (
            <motion.span
              initial={{ opacity: 0, scale: 0.9 }}
              animate={{ opacity: 1, scale: 1 }}
              exit={{ opacity: 0, scale: 0.9 }}
              transition={spring}
              title="The agent is using the browser"
              className="flex shrink-0 items-center gap-1 rounded-full border border-brand/30 bg-brand/10 px-1.5 py-0.5 text-[11px] font-medium text-brand"
            >
              <Bot className="size-3" /> Agent
            </motion.span>
          )}
        </AnimatePresence>
        <Tooltip>
          <TooltipTrigger render={<button type="button" onClick={onClose} className="icon-btn" aria-label="Close browser" />}>
            <X className="size-4" />
          </TooltipTrigger>
          <TooltipContent>Close · ⌘B</TooltipContent>
        </Tooltip>
      </form>

      {/* the native view is placed exactly over this box */}
      <div ref={viewport} className="relative min-h-0 flex-1 bg-background">
        {(!dev.available || !shown) && (
          <div className="absolute inset-0 grid place-items-center p-6 text-center">
            <div className="max-w-[280px]">
              <Globe className="mx-auto mb-3 size-6 text-faint" />
              <p className="text-[13px] text-muted-foreground">
                {dev.available ? "Type an address above, or ask the agent to open a site or what it built." : "The browser runs inside the GeminiCode desktop app."}
              </p>
            </div>
          </div>
        )}
        {agentDriving && <div className="pointer-events-none absolute inset-0 rounded-sm ring-2 ring-brand/50 ring-inset" />}
      </div>
    </div>
  );
}
