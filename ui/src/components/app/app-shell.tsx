"use client";

import * as React from "react";
import { AnimatePresence, motion } from "motion/react";
import { toast } from "sonner";
import { Sheet, SheetContent, SheetDescription, SheetTitle } from "@/components/ui/sheet";
import { api } from "@/lib/api";
import { StoreProvider, useStore } from "@/lib/store";
import { Sidebar } from "./sidebar";
import { Topbar } from "./topbar";
import { Conversation } from "./conversation";
import { Composer } from "./composer";
import { BrowserPane } from "./browser-pane";
import { SettingsDialog } from "./settings-dialog";
import { CommandPalette } from "./command-palette";
import { ResizeHandle, usePersistedWidth } from "./resize-handle";

const spring = { type: "spring", stiffness: 380, damping: 38 } as const;

export function AppShell() {
  return (
    <StoreProvider>
      <Shell />
    </StoreProvider>
  );
}

function Shell() {
  const { dev, chats, projects, activeChatId, config, newChat } = useStore();
  const [localPane, setLocalPane] = React.useState(false);
  const [sidebarHidden, setSidebarHidden] = React.useState(false);
  const [mobileNav, setMobileNav] = React.useState(false);
  const [settings, setSettings] = React.useState(false);
  const [palette, setPalette] = React.useState(false);
  const [dragging, setDragging] = React.useState(false);
  const [sideW, setSideW, resetSideW] = usePersistedWidth("gc.sidebarW", 264, 220, () => Math.min(420, window.innerWidth * 0.32));
  const [paneW, setPaneW, resetPaneW] = usePersistedWidth("gc.paneW", 560, 360, () => Math.max(360, window.innerWidth - (sidebarHidden ? 0 : sideW) - 480));

  // In the desktop app the pane follows the real browser (the agent can open it too).
  const paneOpen = dev.available ? !!dev.visible : localPane;
  const setPane = React.useCallback(
    (open: boolean) => {
      if (!dev.available) return setLocalPane(open);
      api.dev(open ? "show" : "hide").catch((e) => toast.error(String(e)));
    },
    [dev.available],
  );
  const togglePane = React.useCallback(() => setPane(!paneOpen), [setPane, paneOpen]);

  const chat = chats.find((c) => c.id === activeChatId);
  const project = projects.find((p) => p.folder_path === (chat?.workspace_dir ?? config?.workspace_dir));

  React.useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (!(e.metaKey || e.ctrlKey)) return;
      const k = e.key.toLowerCase();
      if (k === "k") { e.preventDefault(); setPalette((v) => !v); }
      else if (k === "b" && !e.shiftKey) { e.preventDefault(); togglePane(); }
      else if (k === "\\") { e.preventDefault(); setSidebarHidden((v) => !v); }
      else if (k === ",") { e.preventDefault(); setSettings(true); }
      else if (k === "n") { e.preventDefault(); newChat(); }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [togglePane, newChat]);

  const sidebarProps = {
    onOpenSettings: () => setSettings(true),
    onOpenPalette: () => setPalette(true),
  };
  const covered = settings || palette || mobileNav || dragging;
  // no width springs while a divider is dragged: the panel must track the pointer 1:1
  const widthTransition = dragging ? { duration: 0 } : spring;

  return (
    <div className="flex h-dvh overflow-hidden bg-background text-foreground">
      {/* desktop sidebar */}
      <AnimatePresence initial={false}>
        {!sidebarHidden && (
          <motion.aside
            key="sidebar"
            initial={{ width: 0, opacity: 0 }}
            animate={{ width: sideW, opacity: 1 }}
            exit={{ width: 0, opacity: 0 }}
            transition={widthTransition}
            className="relative hidden shrink-0 border-r border-white/[0.06] lg:block"
          >
            <div className="h-full overflow-hidden" style={{ width: sideW }}>
              <Sidebar {...sidebarProps} onCollapse={() => setSidebarHidden(true)} />
            </div>
            <ResizeHandle side="right" width={sideW} onResize={setSideW} onReset={resetSideW} onDragChange={setDragging} label="Resize sidebar" />
          </motion.aside>
        )}
      </AnimatePresence>

      {/* mobile / tablet sidebar */}
      <Sheet open={mobileNav} onOpenChange={setMobileNav}>
        <SheetContent side="left" showCloseButton={false} className="w-[min(300px,86vw)] border-r border-white/[0.06] p-0 lg:hidden">
          <SheetTitle className="sr-only">Navigation</SheetTitle>
          <SheetDescription className="sr-only">Projects and sessions</SheetDescription>
          <Sidebar {...sidebarProps} onNavigate={() => setMobileNav(false)} />
        </SheetContent>
      </Sheet>

      {/* main column */}
      <main className="relative flex min-w-0 flex-1 flex-col">
        <Topbar
          project={project?.name ?? ""}
          title={chat?.title || "New session"}
          paneOpen={paneOpen}
          onTogglePane={togglePane}
          onOpenMobileNav={() => setMobileNav(true)}
          sidebarHidden={sidebarHidden}
          onShowSidebar={() => setSidebarHidden(false)}
        />

        <Conversation />

        <div className="pointer-events-none absolute inset-x-0 bottom-0 bg-gradient-to-t from-background via-background/95 to-transparent px-3 pt-10 pb-3 sm:px-7 sm:pb-4">
          <div className="pointer-events-auto">
            <Composer />
          </div>
        </div>
      </main>

      {/* browser: a column on wide screens, a floating panel on narrower ones */}
      <AnimatePresence initial={false}>
        {paneOpen && (
          <>
            <motion.div
              key="scrim"
              initial={{ opacity: 0 }}
              animate={{ opacity: 1 }}
              exit={{ opacity: 0 }}
              onClick={() => setPane(false)}
              className="fixed inset-0 z-30 bg-black/50 backdrop-blur-[2px] xl:hidden"
            />
            <motion.aside
              key="pane"
              initial={{ x: 32, opacity: 0 }}
              animate={{ x: 0, opacity: 1 }}
              exit={{ x: 32, opacity: 0 }}
              transition={spring}
              style={{ ["--pane-w" as string]: `${paneW}px` }}
              className="fixed inset-y-0 right-0 z-40 w-[min(520px,94vw)] border-l border-white/[0.06] shadow-[-30px_0_80px_-20px_rgb(0_0_0/0.7)] xl:relative xl:z-auto xl:w-[var(--pane-w)] xl:shrink-0 xl:shadow-none"
            >
              <ResizeHandle side="left" width={paneW} onResize={setPaneW} onReset={resetPaneW} onDragChange={setDragging} label="Resize browser" className="hidden xl:block" />
              <BrowserPane onClose={() => setPane(false)} covered={covered} />
            </motion.aside>
          </>
        )}
      </AnimatePresence>

      <SettingsDialog open={settings} onOpenChange={setSettings} />
      <CommandPalette
        open={palette}
        onOpenChange={setPalette}
        actions={{ settings: () => setSettings(true), browser: togglePane, sidebar: () => setSidebarHidden((v) => !v) }}
      />
    </div>
  );
}
