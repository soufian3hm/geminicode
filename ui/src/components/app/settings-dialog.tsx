"use client";

import * as React from "react";
import { AnimatePresence, motion } from "motion/react";
import {
  Brain, Cpu, FolderOpen, Keyboard, Plus, Settings2, Shield, Users, X,
} from "lucide-react";
import { cn } from "@/lib/utils";
import { toast } from "sonner";
import { api } from "@/lib/api";
import { accountName, hueFor, shortPath, useStore } from "@/lib/store";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Switch } from "@/components/ui/switch";
import { AccountAvatar, PlanBadge } from "./sidebar";
import { Kbd } from "./kbd";

const sections = [
  { id: "general", label: "General", icon: Settings2 },
  { id: "accounts", label: "Accounts", icon: Users },
  { id: "models", label: "Models & speed", icon: Cpu },
  { id: "permissions", label: "Permissions", icon: Shield },
  { id: "memory", label: "Memory", icon: Brain },
  { id: "shortcuts", label: "Shortcuts", icon: Keyboard },
] as const;
type SectionId = (typeof sections)[number]["id"];

export function SettingsDialog({ open, onOpenChange }: { open: boolean; onOpenChange: (v: boolean) => void }) {
  const [section, setSection] = React.useState<SectionId>("general");
  const current = sections.find((s) => s.id === section)!;

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        showCloseButton={false}
        className="flex h-[min(640px,88dvh)] w-[min(920px,94vw)] max-w-none! gap-0 overflow-hidden rounded-2xl border border-white/[0.09] bg-card p-0 shadow-[0_40px_120px_-30px_rgb(0_0_0/0.9),inset_0_1px_0_rgb(255_255_255/0.05)] sm:max-w-none max-md:flex-col"
      >
        <DialogTitle className="sr-only">Settings</DialogTitle>
        <DialogDescription className="sr-only">Configure GeminiCode</DialogDescription>

        {/* nav: vertical on desktop, scrollable chips on small screens */}
        <nav className="flex shrink-0 flex-col border-white/[0.06] bg-sidebar p-3 md:w-[212px] md:border-r max-md:border-b">
          <div className="mb-2 flex items-center justify-between px-2 pt-1">
            <span className="text-[13px] font-semibold">Settings</span>
            <button onClick={() => onOpenChange(false)} className="icon-btn size-7 md:hidden" aria-label="Close">
              <X className="size-4" />
            </button>
          </div>
          <div className="flex gap-0.5 max-md:overflow-x-auto max-md:[scrollbar-width:none] md:flex-col">
            {sections.map((s) => {
              const on = s.id === section;
              return (
                <button
                  key={s.id}
                  onClick={() => setSection(s.id)}
                  className={cn(
                    "relative flex h-8 shrink-0 items-center gap-2.5 rounded-md px-2.5 text-left text-[13px] transition-colors focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none",
                    on ? "text-foreground" : "text-muted-foreground hover:bg-white/[0.035] hover:text-foreground",
                  )}
                >
                  {on && (
                    <motion.span
                      layoutId="settings-nav"
                      transition={{ type: "spring", stiffness: 520, damping: 40 }}
                      className="absolute inset-0 rounded-md bg-white/[0.07] shadow-[inset_0_1px_0_rgb(255_255_255/0.04)]"
                    />
                  )}
                  <s.icon className="relative size-4 shrink-0" />
                  <span className="relative whitespace-nowrap">{s.label}</span>
                </button>
              );
            })}
          </div>
        </nav>

        <div className="relative min-h-0 min-w-0 flex-1 overflow-y-auto">
          <button onClick={() => onOpenChange(false)} className="icon-btn absolute top-3 right-3 size-7 max-md:hidden" aria-label="Close">
            <X className="size-4" />
          </button>
          <AnimatePresence mode="wait">
            <motion.div
              key={section}
              initial={{ opacity: 0, y: 6 }}
              animate={{ opacity: 1, y: 0 }}
              exit={{ opacity: 0, y: -4 }}
              transition={{ type: "spring", stiffness: 520, damping: 42 }}
              className="px-5 py-5 sm:px-7 sm:py-6"
            >
              <h2 className="text-[16px] font-semibold tracking-tight">{current.label}</h2>
              <Body id={section} />
            </motion.div>
          </AnimatePresence>
        </div>
      </DialogContent>
    </Dialog>
  );
}

function Sub({ children }: { children: React.ReactNode }) {
  return <p className="mt-1 mb-5 text-[12.5px] text-faint">{children}</p>;
}

function Group({ children }: { children: React.ReactNode }) {
  return <div className="mb-4 divide-y divide-white/[0.06] overflow-hidden rounded-xl border border-white/[0.07] bg-white/[0.015]">{children}</div>;
}

function Row({ title, hint, children, icon }: { title: string; hint?: string; children?: React.ReactNode; icon?: React.ReactNode }) {
  return (
    <div className="flex items-center gap-3.5 px-4 py-3 max-sm:flex-wrap">
      {icon && <span className="grid size-8 shrink-0 place-items-center rounded-lg border border-white/[0.07] bg-white/[0.03] text-muted-foreground">{icon}</span>}
      <div className="min-w-0 flex-1">
        <div className="text-[13px] font-medium">{title}</div>
        {hint && <div className="mt-0.5 text-[12px] text-faint">{hint}</div>}
      </div>
      <div className="flex shrink-0 items-center gap-2">{children}</div>
    </div>
  );
}

function Btn({ children, primary, onClick }: { children: React.ReactNode; primary?: boolean; onClick?: () => void }) {
  return (
    <button
      onClick={onClick}
      className={cn(
        "inline-flex h-8 items-center gap-1.5 rounded-lg px-3 text-[12.5px] font-medium transition-[background-color,transform] focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none active:scale-[0.97]",
        primary ? "bg-foreground text-background hover:opacity-90" : "border border-white/[0.09] bg-white/[0.03] hover:bg-white/[0.07]",
      )}
    >
      {children}
    </button>
  );
}

function Segmented({ options, value, onChange }: { options: string[]; value: string; onChange: (v: string) => void }) {
  const id = React.useId();
  return (
    <div role="radiogroup" className="flex rounded-lg border border-white/[0.07] bg-black/25 p-0.5">
      {options.map((o) => (
        <button
          key={o}
          role="radio"
          aria-checked={value === o}
          onClick={() => onChange(o)}
          className={cn("relative h-7 rounded-md px-3 text-[12px] font-medium transition-colors", value === o ? "text-foreground" : "text-faint hover:text-muted-foreground")}
        >
          {value === o && (
            <motion.span layoutId={`seg-${id}`} transition={{ type: "spring", stiffness: 520, damping: 38 }} className="absolute inset-0 rounded-md bg-white/[0.09]" />
          )}
          <span className="relative">{o}</span>
        </button>
      ))}
    </div>
  );
}

function Status({ ok, children }: { ok: boolean; children: React.ReactNode }) {
  return (
    <span className={cn("inline-flex items-center gap-1.5 text-[12px]", ok ? "text-ok" : "text-faint")}>
      <span className={cn("size-1.5 rounded-full", ok ? "bg-ok" : "bg-faint/60")} />
      {children}
    </span>
  );
}

function Body({ id }: { id: SectionId }) {
  const { config, accounts, thinkingLevels, setConfig, selectAccount } = useStore();
  const [chrome, setChrome] = React.useState(false);
  if (!config) return null;
  const cap = (t: string) => t.charAt(0).toUpperCase() + t.slice(1);

  switch (id) {
    case "general":
      return (
        <>
          <Sub>Where projects live and how Gemini runs.</Sub>
          <Group>
            <Row title="Current project" hint={shortPath(config.workspace_dir)}>
              <Btn onClick={() => api.pickFolder().catch(() => {})}><FolderOpen className="size-3.5" /> Change</Btn>
            </Row>
            <Row title="New projects folder" hint={shortPath(config.projects_root_dir) || "Not set"} />
            <Row title="Show Gemini's Chrome window" hint="Off: Chrome runs invisibly in the background">
              <Switch
                checked={chrome}
                onCheckedChange={(v) => {
                  setChrome(v);
                  api.showChrome(v).catch((e) => toast.error(String(e)));
                }}
              />
            </Row>
          </Group>
        </>
      );
    case "accounts":
      return (
        <>
          <Sub>Switching changes new chats only. Running tasks keep their account.</Sub>
          <Group>
            {accounts.map((a) => (
              <Row key={a.id} title={accountName(a)} hint={a.plan_tier ? `Gemini ${a.plan_tier}` : undefined} icon={<AccountAvatar initial={accountName(a).charAt(0).toUpperCase()} hue={hueFor(accountName(a))} className="size-8" />}>
                <Status ok={a.auth === "authenticated"}>{a.auth === "authenticated" ? "Signed in" : "Sign in needed"}</Status>
                {a.id === config.active_account_id ? (
                  <span className="text-[12px] font-medium text-brand">Active</span>
                ) : (
                  <Btn onClick={() => selectAccount(a.id)}>Use</Btn>
                )}
              </Row>
            ))}
          </Group>
          <Btn onClick={() => api.addAccount().then(() => toast("Sign in to the new account in the window that opened")).catch((e) => toast.error(String(e)))}>
            <Plus className="size-3.5" /> Add Google account
          </Btn>
        </>
      );
    case "models":
      return (
        <>
          <Sub>Quality and what happens when a model is busy.</Sub>
          <Group>
            {thinkingLevels.length > 1 && (
              <Row title="Thinking" hint="Higher is slower but more careful">
                <Segmented options={thinkingLevels.map(cap)} value={cap(config.thinking_level)} onChange={(v) => setConfig({ thinking_level: v.toLowerCase() })} />
              </Row>
            )}
            <Row title="Switch model when rate limited" hint="Keeps working on another model instead of waiting">
              <Switch checked={!!config.auto_fallback_on_rate_limit} onCheckedChange={(v) => setConfig({ auto_fallback_on_rate_limit: v })} />
            </Row>
            <Row title="Escalate to a stronger model when stuck" hint="Used after repeated failed repairs">
              <Switch checked={!!config.auto_escalate_model} onCheckedChange={(v) => setConfig({ auto_escalate_model: v })} />
            </Row>
          </Group>
        </>
      );
    case "permissions":
      return (
        <>
          <Sub>What the agent may do without asking you first.</Sub>
          <Group>
            <Row title="Run terminal commands" hint="npm, git, builds and deploys inside the project">
              <Switch checked={config.auto_approve_commands !== false} onCheckedChange={(v) => setConfig({ auto_approve_commands: v })} />
            </Row>
          </Group>
        </>
      );
    case "memory":
      return (
        <>
          <Sub>What the agent always knows. Edit these files in any editor.</Sub>
          <Group>
            <Row title="Global instructions" hint="~/.geminicode/GEMINICODE.md · every project" />
            <Row title="Project instructions" hint="GEMINICODE.md, AGENTS.md, CLAUDE.md or .cursorrules in the project" />
            <Row title="Memories" hint="~/.geminicode/memory · saved by the agent when you ask it to remember" />
          </Group>
        </>
      );
    case "shortcuts":
      return (
        <>
          <Sub>Everything is reachable from the keyboard.</Sub>
          <Group>
            {[
              ["Command palette", "⌘K"],
              ["New session", "⌘N"],
              ["Toggle browser", "⌘B"],
              ["Toggle sidebar", "⌘\\"],
              ["Settings", "⌘,"],
              ["Send", "Enter"],
              ["New line", "Shift Enter"],
              ["Stop the agent", "Esc"],
            ].map(([l, k]) => (
              <Row key={l} title={l}><Kbd className="h-6 px-2 text-[11.5px]">{k}</Kbd></Row>
            ))}
          </Group>
        </>
      );
  }
}
