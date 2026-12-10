"use client";

import * as React from "react";
import { AnimatePresence, motion } from "motion/react";
import { ArrowUp, Brain, ChevronDown, FolderOpen, ShieldCheck, Sparkles, Square, Zap } from "lucide-react";
import { shortPath, useStore } from "@/lib/store";
import { cn } from "@/lib/utils";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";

const modes = ["Build", "Agent", "Ask"] as const;
type Mode = (typeof modes)[number];
const modeHint: Record<Mode, string> = {
  Build: "Plans and writes whole apps with parallel workers",
  Agent: "Edits, runs commands, uses the browser",
  Ask: "Answers only, changes nothing",
};
const cap = (t: string) => t.charAt(0).toUpperCase() + t.slice(1);

export function Composer() {
  const { config, models, thinkingLevels, setConfig, send, stop, live, activeChatId, tokens } = useStore();
  const mode: Mode = !config ? "Build" : !config.agent_mode ? "Ask" : config.hyper_build_mode ? "Build" : "Agent";
  const setMode = (m: Mode) => setConfig({ agent_mode: m !== "Ask", hyper_build_mode: m === "Build" });
  const model = config?.active_model_id ?? "auto";
  const think = config?.thinking_level ?? "";
  const busy = !!(activeChatId && live[activeChatId]);
  const [value, setValue] = React.useState("");
  const ref = React.useRef<HTMLTextAreaElement>(null);
  const submit = () => {
    const v = value.trim();
    if (!v || busy) return;
    setValue("");
    send(v);
  };

  React.useEffect(() => {
    const el = ref.current;
    if (!el) return;
    el.style.height = "0px";
    el.style.height = `${Math.min(el.scrollHeight, 220)}px`;
  }, [value]);

  const can = value.trim().length > 0;
  const hyper = mode === "Build";
  // bumps each time Hyper Build is switched on, to replay the ignition sweep
  const [ignite, setIgnite] = React.useState(0);
  const prevHyper = React.useRef(hyper);
  React.useEffect(() => {
    if (hyper && !prevHyper.current) setIgnite((n) => n + 1);
    prevHyper.current = hyper;
  }, [hyper]);

  return (
    <div className="mx-auto w-full max-w-[760px]">
      <div
        className={cn(
          "relative rounded-xl border bg-card transition-[border-color] duration-300",
          hyper ? "hyper-ring border-transparent" : "border-white/[0.09]",
          hyper && busy && "is-running",
        )}
        data-hyper={hyper || undefined}
      >
      <AnimatePresence>
        {ignite > 0 && hyper && (
          <motion.span
            key={ignite}
            aria-hidden
            initial={{ opacity: 0 }}
            animate={{ opacity: [0, 1, 0] }}
            transition={{ duration: 1.1, times: [0, 0.25, 1], ease: [0.22, 1, 0.36, 1] }}
            className="pointer-events-none absolute inset-0 z-10 overflow-hidden rounded-xl"
          >
            <motion.span
              initial={{ x: "-110%" }}
              animate={{ x: "110%" }}
              transition={{ duration: 1.05, ease: [0.22, 1, 0.36, 1] }}
              className="absolute inset-y-0 left-0 w-full bg-[linear-gradient(100deg,transparent_20%,oklch(0.8_0.13_250/0.16)_45%,oklch(0.92_0.1_85/0.22)_50%,oklch(0.8_0.13_250/0.16)_55%,transparent_80%)]"
            />
          </motion.span>
        )}
      </AnimatePresence>
      <div className="rounded-[inherit] bg-card shadow-[0_24px_60px_-24px_rgb(0_0_0/0.85),inset_0_1px_0_rgb(255_255_255/0.04)] transition-[border-color,box-shadow] focus-within:border-brand/40 focus-within:shadow-[0_24px_60px_-24px_rgb(0_0_0/0.85),0_0_0_4px_oklch(0.7_0.15_275/0.08),inset_0_1px_0_rgb(255_255_255/0.04)]">
        <textarea
          ref={ref}
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
              e.preventDefault();
              submit();
            } else if (e.key === "Escape" && busy) {
              stop();
            }
          }}
          rows={1}
          placeholder={mode === "Ask" ? "Ask anything about this project…" : "Ask to make changes, build an app, fix errors, or use the browser…"}
          className="block max-h-[220px] min-h-[96px] w-full resize-none bg-transparent px-4 pt-3.5 pb-2 text-[14px] leading-relaxed placeholder:text-faint focus:outline-none"
        />
        <div className="flex items-center gap-1 border-t border-white/[0.05] bg-black/15 px-2 py-1.5">
          <div role="radiogroup" aria-label="Mode" className="relative flex rounded-lg border border-white/[0.06] bg-black/25 p-0.5">
            {modes.map((m) => (
              <button
                key={m}
                title={modeHint[m]}
                role="radio"
                aria-checked={mode === m}
                onClick={() => setMode(m)}
                className={cn(
                  "relative h-6 rounded-md px-2.5 text-[12px] font-medium transition-colors focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none",
                  mode === m ? "text-foreground" : "text-faint hover:text-muted-foreground",
                )}
              >
                {mode === m && (
                  <motion.span
                    layoutId="mode-pill"
                    transition={{ type: "spring", stiffness: 520, damping: 38 }}
                    className="absolute inset-0 rounded-md bg-white/[0.09] shadow-[inset_0_1px_0_rgb(255_255_255/0.06)]"
                  />
                )}
                <span className="relative flex items-center gap-1">
                  {m === "Build" && (
                    <motion.span
                      key={m === mode ? `on-${ignite}` : "off"}
                      initial={m === mode && ignite > 0 ? { scale: 0.4, rotate: -30, opacity: 0 } : false}
                      animate={{ scale: 1, rotate: 0, opacity: 1 }}
                      transition={{ type: "spring", stiffness: 520, damping: 18 }}
                      className="grid"
                    >
                      <Zap className={cn("size-3", m === mode ? "fill-[oklch(0.88_0.13_85)] text-[oklch(0.88_0.13_85)]" : "text-faint")} />
                    </motion.span>
                  )}
                  <span className={cn(m === "Build" && m === mode && "hyper-text font-semibold")}>{m === "Build" ? "Hyper Build" : m}</span>
                </span>
              </button>
            ))}
          </div>

          <span className="flex-1" />
          <DropdownMenu>
            <DropdownMenuTrigger render={<button className="pick-btn" />}>
              <Sparkles className="size-3.5 text-brand" />
              <span className="max-sm:hidden">{models.find((m) => m.id === model)?.pill_label ?? models.find((m) => m.id === model)?.menu_title ?? cap(model)}</span>
              <ChevronDown className="size-3 text-faint" />
            </DropdownMenuTrigger>
            <DropdownMenuContent align="start" side="top" sideOffset={8} className="min-w-56">
              <DropdownMenuGroup>
                <DropdownMenuLabel>Model</DropdownMenuLabel>
                <DropdownMenuRadioGroup value={model} onValueChange={(v) => setConfig({ active_model_id: String(v) })}>
                  {models.map((m) => (
                    <DropdownMenuRadioItem key={m.id} value={m.id} disabled={m.availability?.state === "rate_limited"}>
                      <span className="flex flex-col">
                        <span>{m.menu_title ?? m.pill_label ?? m.id}</span>
                        {m.model_tag && <span className="text-[11px] text-muted-foreground">{m.model_tag}</span>}
                      </span>
                    </DropdownMenuRadioItem>
                  ))}
                </DropdownMenuRadioGroup>
              </DropdownMenuGroup>
            </DropdownMenuContent>
          </DropdownMenu>

          <DropdownMenu>
            <DropdownMenuTrigger render={<button className="pick-btn" />}>
              <Brain className="size-3.5 text-muted-foreground" />
              <span className="max-sm:hidden">{cap(think)}</span>
              <ChevronDown className="size-3 text-faint" />
            </DropdownMenuTrigger>
            <DropdownMenuContent align="start" side="top" sideOffset={8} className="min-w-40">
              <DropdownMenuGroup>
                <DropdownMenuLabel>Thinking</DropdownMenuLabel>
                <DropdownMenuRadioGroup value={think} onValueChange={(v) => setConfig({ thinking_level: String(v) })}>
                  {(thinkingLevels.length ? thinkingLevels : [think]).map((t) => (
                    <DropdownMenuRadioItem key={t} value={t}>
                      {cap(t)}
                    </DropdownMenuRadioItem>
                  ))}
                </DropdownMenuRadioGroup>
              </DropdownMenuGroup>
            </DropdownMenuContent>
          </DropdownMenu>

          {busy ? (
            <motion.button
              aria-label="Stop"
              onClick={() => stop()}
              whileTap={{ scale: 0.9 }}
              className="ml-1 grid size-7 place-items-center rounded-md bg-[oklch(0.56_0.19_277)] text-white focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none"
            >
              <Square className="size-3.5 fill-current" />
            </motion.button>
          ) : (
          <motion.button
            aria-label="Send"
            onClick={submit}
            disabled={!can}
            whileTap={can ? { scale: 0.9 } : undefined}
            transition={{ type: "spring", stiffness: 600, damping: 30 }}
            className={cn(
              "ml-1 grid size-7 place-items-center rounded-md transition-colors focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none",
              can ? "bg-[oklch(0.56_0.19_277)] text-white hover:bg-[oklch(0.6_0.19_277)]" : "bg-white/[0.07] text-faint",
            )}
          >
            <ArrowUp className="size-4" strokeWidth={2.4} />
          </motion.button>
          )}
        </div>
      </div>
      </div>
      <div className="mt-2 flex items-center gap-4 px-2 text-[11.5px] text-faint">
        <span className="flex items-center gap-1.5">
          <ShieldCheck className="size-3.5" /> {config?.auto_approve_commands === false ? "Asks before commands" : "Commands allowed"}
        </span>
        <span className="flex min-w-0 items-center gap-1.5 max-sm:hidden">
          <FolderOpen className="size-3.5 shrink-0" />
          <span className="truncate">{shortPath(config?.workspace_dir)}</span>
        </span>
        {tokens > 0 && <span className="ml-auto shrink-0 tabular-nums">{tokens >= 1000 ? `${(tokens / 1000).toFixed(1)}k` : tokens} tokens</span>}
      </div>
    </div>
  );
}
