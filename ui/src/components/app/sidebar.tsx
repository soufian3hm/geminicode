"use client";

import * as React from "react";
import { motion, AnimatePresence } from "motion/react";
import { FolderPlus, ListFilter, PanelLeftClose, Plus, Search, Settings, Check, UserPlus, Command as CommandIcon } from "lucide-react";
import { cn } from "@/lib/utils";
import { api, type Chat } from "@/lib/api";
import { accountName, hueFor, relTime, useStore } from "@/lib/store";

export type SessionState = "running" | "done" | "idle";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuShortcut,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { Kbd } from "./kbd";

const spring = { type: "spring", stiffness: 520, damping: 38, mass: 0.7 } as const;

export function StatusDot({ state }: { state: SessionState }) {
  return (
    <span className="relative flex size-2 shrink-0 items-center justify-center">
      {state === "running" && (
        <span className="absolute inline-flex size-full animate-ping rounded-full bg-brand opacity-50 [animation-duration:1.8s]" />
      )}
      <span
        className={cn(
          "relative inline-flex size-1.5 rounded-full",
          state === "running" && "bg-brand",
          state === "done" && "bg-ok",
          state === "idle" && "bg-faint/60",
        )}
      />
    </span>
  );
}

function NavItem({ icon, label, onClick, kbd }: { icon: React.ReactNode; label: string; onClick: () => void; kbd?: string }) {
  return (
    <button
      onClick={onClick}
      className="group flex h-8 w-full items-center gap-2.5 rounded-md px-2 text-left text-[13px] text-foreground/90 transition-colors hover:bg-white/[0.05] focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none active:bg-white/[0.07]"
    >
      <span className="grid size-4 place-items-center text-muted-foreground group-hover:text-foreground">{icon}</span>
      {label}
      {kbd && <Kbd className="ml-auto opacity-0 group-hover:opacity-100">{kbd}</Kbd>}
    </button>
  )
}

/** GeminiCode mark: a terminal prompt in a rounded tile. */
export function BrandMark({ className }: { className?: string }) {
  return (
    <svg viewBox="0 0 24 24" fill="none" className={className} aria-hidden>
      <rect x="2.5" y="2.5" width="19" height="19" rx="5.5" stroke="currentColor" strokeWidth="1.6" />
      <path d="M7.5 9.5l3 2.5-3 2.5" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" />
      <path d="M12.5 15h4" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round" />
    </svg>
  );
}

export function AccountAvatar({ initial, hue, className }: { initial: string; hue: number; className?: string }) {
  return (
    <span
      className={cn("grid size-6 shrink-0 place-items-center rounded-full text-[11px] font-semibold", className)}
      style={{ background: `oklch(0.32 0.07 ${hue})`, color: `oklch(0.86 0.1 ${hue})` }}
    >
      {initial}
    </span>
  );
}

interface SidebarProps {
  onNavigate?: () => void;
  onOpenSettings: () => void;
  onOpenPalette: () => void;
  onCollapse?: () => void;
}

export function useOpenChat() {
  const { config, openProject, selectChat } = useStore();
  return React.useCallback(
    async (c: Chat) => {
      if (c.workspace_dir && config && c.workspace_dir !== config.workspace_dir) await openProject(c.workspace_dir);
      await selectChat(c.id);
    },
    [config, openProject, selectChat],
  );
}

export function Sidebar({ onNavigate, onOpenSettings, onOpenPalette, onCollapse }: SidebarProps) {
  const { projects, chats, config, accounts, live, activeChatId, newChat, pickFolder, selectAccount, servers } = useStore();
  const openChat = useOpenChat();
  const me = accounts.find((a) => a.id === config?.active_account_id) ?? accounts[0];

  const [onlyProject, setOnlyProject] = React.useState(false);
  const projectName = (dir?: string | null) => projects.find((p) => p.folder_path === dir)?.name;
  const list = React.useMemo(
    () =>
      [...chats]
        .filter((c) => !onlyProject || c.workspace_dir === config?.workspace_dir)
        .sort((a, b) => (b.updated_at ?? "").localeCompare(a.updated_at ?? "")),
    [chats, onlyProject, config?.workspace_dir],
  );

  return (
    <div className="flex h-full w-full flex-col bg-sidebar text-sidebar-foreground">
      <div className="flex h-12 shrink-0 items-center gap-1 pr-2 pl-3">
        <BrandMark className="size-6" />
        <span className="ml-1.5 flex-1 text-[13px] font-semibold tracking-tight">GeminiCode</span>
        <Tooltip>
          <TooltipTrigger render={<button onClick={onOpenPalette} className="icon-btn" aria-label="Search" />}>
            <Search className="size-4" />
          </TooltipTrigger>
          <TooltipContent>Search · ⌘K</TooltipContent>
        </Tooltip>
        {onCollapse && (
          <Tooltip>
            <TooltipTrigger render={<button onClick={onCollapse} className="icon-btn" aria-label="Hide sidebar" />}>
              <PanelLeftClose className="size-4" />
            </TooltipTrigger>
            <TooltipContent>Hide sidebar · ⌘\</TooltipContent>
          </Tooltip>
        )}
      </div>

      <div className="space-y-px px-2 pb-3">
        <button
          onClick={() => { newChat(); onNavigate?.(); }}
          className="group flex h-8 w-full items-center gap-2.5 rounded-md bg-white/[0.05] px-2 text-left text-[13px] font-medium transition-colors hover:bg-white/[0.08] focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none active:bg-white/[0.1]"
        >
          <Plus className="size-4 text-muted-foreground group-hover:text-foreground" />
          New session
          <Kbd className="ml-auto opacity-0 group-hover:opacity-100">⌘N</Kbd>
        </button>
        <NavItem icon={<FolderPlus className="size-4" />} label="Open project" onClick={() => pickFolder()} />
        <NavItem icon={<Settings className="size-4" />} label="Customize" onClick={onOpenSettings} kbd="⌘," />
      </div>

      <div className="flex h-8 items-center px-4 text-[12.5px] font-medium text-muted-foreground">
        Sessions
        <Tooltip>
          <TooltipTrigger
            render={
              <button
                onClick={() => setOnlyProject((v) => !v)}
                aria-pressed={onlyProject}
                className={cn("icon-btn ml-auto size-6", onlyProject && "bg-white/[0.08] text-foreground")}
                aria-label="Only this project"
              />
            }
          >
            <ListFilter className="size-3.5" />
          </TooltipTrigger>
          <TooltipContent>{onlyProject ? "Showing this project only" : "Show this project only"}</TooltipContent>
        </Tooltip>
      </div>

      <nav className="min-h-0 flex-1 overflow-y-auto px-2 pb-3" aria-label="Sessions">
        {list.length === 0 && <p className="px-2 py-2 text-[12.5px] text-faint">No sessions yet</p>}
        <ul className="space-y-px">
          {list.map((c) => {
            const active = c.id === activeChatId;
            const running = !!live[c.id];
            const srv = servers.find((x) => x.workspace_dir === c.workspace_dir);
            return (
              <li key={c.id} className="relative">
                {active && <motion.span layoutId="session-active" transition={spring} className="absolute inset-0 rounded-md bg-white/[0.07]" />}
                <button
                  onClick={() => { openChat(c); onNavigate?.(); }}
                  title={projectName(c.workspace_dir) ?? c.workspace_dir ?? ""}
                  className={cn(
                    "relative flex h-8 w-full items-center gap-2 rounded-md px-2 text-left text-[13px] transition-colors focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none",
                    active ? "text-foreground" : "text-foreground/80 hover:bg-white/[0.04] hover:text-foreground",
                  )}
                >
                  {running && <StatusDot state="running" />}
                  <span className="min-w-0 flex-1 truncate">{c.title || "New session"}</span>
                  {srv?.port && !running && <span className="size-1.5 shrink-0 rounded-full bg-ok" title={`Running on :${srv.port}`} />}
                  <span className="shrink-0 text-[11.5px] text-faint tabular-nums">{relTime(c.updated_at)}</span>
                </button>
              </li>
            );
          })}
        </ul>
      </nav>

      {/* account */}
      <div className="border-t border-white/[0.06] p-2">
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <button className="flex w-full items-center gap-2.5 rounded-lg px-2 py-1.5 text-left transition-colors hover:bg-white/[0.04] focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none data-[popup-open]:bg-white/[0.05]" />
            }
          >
            <AccountAvatar initial={accountName(me).charAt(0).toUpperCase()} hue={hueFor(accountName(me))} className="size-7" />
            <span className="min-w-0 flex-1">
              <span className="block truncate text-[12.5px] font-medium">{me ? accountName(me) : "No account"}</span>
              <span className="block text-[11px] text-faint">
                {accounts.length} account{accounts.length === 1 ? "" : "s"} · {me?.auth === "authenticated" ? "signed in" : "not signed in"}
              </span>
            </span>
            {me?.plan_tier && <PlanBadge plan={me.plan_tier} />}
          </DropdownMenuTrigger>
          <DropdownMenuContent side="top" align="start" sideOffset={8} className="w-[var(--anchor-width)] min-w-64">
            <DropdownMenuGroup>
              <DropdownMenuLabel>Gemini accounts</DropdownMenuLabel>
              {accounts.map((a) => (
                <DropdownMenuItem key={a.id} onClick={() => selectAccount(a.id)} className="gap-2.5 py-1.5">
                  <AccountAvatar initial={accountName(a).charAt(0).toUpperCase()} hue={hueFor(accountName(a))} />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[13px]">{accountName(a)}</span>
                    <span className="block text-[11px] text-muted-foreground">{a.plan_tier ?? "Gemini"} · {a.auth === "authenticated" ? "ready" : "sign in needed"}</span>
                  </span>
                  {a.id === me?.id && <Check className="size-4 text-brand" />}
                </DropdownMenuItem>
              ))}
              <DropdownMenuItem onClick={() => api.addAccount().catch(() => {})} className="gap-2.5">
                <UserPlus className="size-4" /> Add account
              </DropdownMenuItem>
            </DropdownMenuGroup>
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={onOpenPalette} className="gap-2.5">
              <CommandIcon className="size-4" /> Command palette <DropdownMenuShortcut>⌘K</DropdownMenuShortcut>
            </DropdownMenuItem>
            <DropdownMenuItem onClick={onOpenSettings} className="gap-2.5">
              <Settings className="size-4" /> Settings <DropdownMenuShortcut>⌘,</DropdownMenuShortcut>
            </DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </div>
  );
}

export function PlanBadge({ plan }: { plan: string }) {
  return (
    <span
      className={cn(
        "shrink-0 rounded-full border px-1.5 py-px text-[9.5px] font-semibold tracking-wider uppercase",
        /ultra/i.test(plan) ? "border-[oklch(0.78_0.12_300/0.3)] text-[oklch(0.82_0.1_300)]" : "border-white/10 text-muted-foreground",
      )}
    >
      {plan}
    </span>
  );
}
