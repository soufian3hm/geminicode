"use client";

import * as React from "react";
import { AnimatePresence, motion } from "motion/react";
import { ChevronRight, Globe, Menu, PanelLeftOpen, Square } from "lucide-react";
import { api } from "@/lib/api";
import { useStore } from "@/lib/store";
import { toast } from "sonner";
import { cn } from "@/lib/utils";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";

interface TopbarProps {
  project: string;
  title: string;
  paneOpen: boolean;
  onTogglePane: () => void;
  onOpenMobileNav: () => void;
  sidebarHidden: boolean;
  onShowSidebar: () => void;
}

export function Topbar({ project, title, paneOpen, onTogglePane, onOpenMobileNav, sidebarHidden, onShowSidebar }: TopbarProps) {
  const { servers, config, refresh } = useStore();
  const server = servers.find((x) => x.workspace_dir === config?.workspace_dir) ?? servers[0];
  const serverUp = !!server;
  const host = server?.url ? server.url.replace(/^https?:\/\//, "").replace(/\/$/, "") : `localhost:${server?.port ?? ""}`;

  const stopServer = async () => {
    if (!server) return;
    try {
      await api.stopServer(server.workspace_dir);
      toast("Dev server stopped", { description: `${host} is free again.` });
      await refresh();
    } catch (e) {
      toast.error(e instanceof Error ? e.message : String(e));
    }
  };
  const openServer = () => {
    if (server?.url) api.dev("navigate", { url: server.url }).catch((e) => toast.error(String(e)));
  };

  return (
    // `@container` lets the bar adapt to its OWN width (sidebar/pane open or not), never wrapping to two rows.
    <header className="@container flex h-13 shrink-0 items-center gap-1.5 border-b border-white/[0.06] pr-2.5 pl-3 lg:pl-5">
      <button onClick={onOpenMobileNav} className="icon-btn lg:hidden" aria-label="Open navigation">
        <Menu className="size-4" />
      </button>
      {sidebarHidden && (
        <Tooltip>
          <TooltipTrigger render={<button onClick={onShowSidebar} className="icon-btn max-lg:hidden" aria-label="Show sidebar" />}>
            <PanelLeftOpen className="size-4" />
          </TooltipTrigger>
          <TooltipContent>Show sidebar · ⌘\</TooltipContent>
        </Tooltip>
      )}

      <div className="flex min-w-0 flex-1 items-center gap-1.5 text-[13px]">
        {project && <span className="shrink-0 text-faint @max-md:hidden">{project}</span>}
        {project && <ChevronRight className="size-3.5 shrink-0 text-faint/70 @max-md:hidden" />}
        <span className="truncate font-medium">{title}</span>
      </div>

      <div className="flex shrink-0 items-center gap-1">
        <AnimatePresence initial={false} mode="popLayout">
          {serverUp ? (
            <motion.div
              key="up"
              layout
              initial={{ opacity: 0, scale: 0.96 }}
              animate={{ opacity: 1, scale: 1 }}
              exit={{ opacity: 0, scale: 0.96 }}
              transition={{ type: "spring", stiffness: 500, damping: 36 }}
              className="flex items-center gap-1"
            >
              <button
                onClick={openServer}
                className="flex h-7 items-center gap-2 rounded-md border border-white/[0.08] bg-white/[0.03] px-2.5 font-mono text-[11.5px] text-foreground/90 transition-colors hover:bg-white/[0.06]"
              >
                <span className="size-1.5 rounded-full bg-ok shadow-[0_0_0_3px_oklch(0.76_0.15_160/0.15)]" />
                <span className="@max-sm:hidden">{host}</span>
                <span className="hidden @max-sm:inline">:{server?.port}</span>
              </button>
              <Tooltip>
                <TooltipTrigger
                  render={
                    <button
                      onClick={stopServer}
                      className="flex h-7 items-center gap-1.5 rounded-md border border-[oklch(0.66_0.2_22/0.3)] bg-[oklch(0.66_0.2_22/0.1)] px-2 text-[12px] font-medium text-[oklch(0.8_0.12_22)] transition-colors hover:bg-[oklch(0.66_0.2_22/0.18)] focus-visible:ring-2 focus-visible:ring-destructive/50 focus-visible:outline-none active:scale-[0.97]"
                    />
                  }
                >
                  <Square className="size-3 fill-current" />
                  <span className="@max-2xl:hidden">Stop server</span>
                </TooltipTrigger>
                <TooltipContent>Stop the dev server</TooltipContent>
              </Tooltip>
            </motion.div>
          ) : null}
        </AnimatePresence>

        {serverUp && <span className="mx-1 h-4 w-px bg-white/[0.08] @max-sm:hidden" />}

        <BarButton icon={<Globe className="size-4" />} label="Browser" active={paneOpen} onClick={onTogglePane} hint="⌘B" />
      </div>
    </header>
  );
}

function BarButton({
  icon,
  label,
  active,
  onClick,
  className,
  hint,
}: {
  icon: React.ReactNode;
  label: string;
  active?: boolean;
  onClick?: () => void;
  className?: string;
  hint?: string;
}) {
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <button
            onClick={onClick}
            aria-pressed={active}
            className={cn(
              "flex h-7 items-center gap-1.5 rounded-md px-2 text-[12.5px] whitespace-nowrap text-muted-foreground transition-colors hover:bg-white/[0.05] hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none active:scale-[0.97]",
              active && "bg-white/[0.07] text-foreground",
              className,
            )}
          />
        }
      >
        {icon}
        <span className="@max-3xl:hidden">{label}</span>
      </TooltipTrigger>
      <TooltipContent>{hint ? `${label} · ${hint}` : label}</TooltipContent>
    </Tooltip>
  );
}
