"use client";

import { FolderOpen, FolderPlus, Globe, MessageSquarePlus, PanelLeft, Settings, Square } from "lucide-react";
import {
  Command,
  CommandDialog,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandSeparator,
  CommandShortcut,
} from "@/components/ui/command";
import { relTime, useStore } from "@/lib/store";
import { StatusDot, useOpenChat } from "./sidebar";

interface Props {
  open: boolean;
  onOpenChange: (v: boolean) => void;
  actions: { settings: () => void; browser: () => void; sidebar: () => void };
}

export function CommandPalette({ open, onOpenChange, actions }: Props) {
  const { projects, chats, live, newChat, pickFolder, openProject, stop, activeChatId } = useStore();
  const openChat = useOpenChat();
  const run = (fn: () => void) => () => {
    onOpenChange(false);
    fn();
  };
  const busy = !!(activeChatId && live[activeChatId]);
  const nameOf = (dir?: string | null) => projects.find((p) => p.folder_path === dir)?.name ?? "";

  return (
    <CommandDialog open={open} onOpenChange={onOpenChange} className="sm:max-w-[560px]">
      <Command>
        <CommandInput placeholder="Search sessions, projects and actions…" />
        <CommandList className="max-h-[min(380px,60dvh)]">
          <CommandEmpty>Nothing found.</CommandEmpty>
          <CommandGroup heading="Actions">
            <CommandItem onSelect={run(() => newChat())}>
              <MessageSquarePlus /> New session <CommandShortcut>⌘N</CommandShortcut>
            </CommandItem>
            <CommandItem onSelect={run(() => pickFolder())}>
              <FolderPlus /> Open a project folder…
            </CommandItem>
            <CommandItem onSelect={run(actions.browser)}>
              <Globe /> Toggle browser <CommandShortcut>⌘B</CommandShortcut>
            </CommandItem>
            <CommandItem onSelect={run(actions.sidebar)}>
              <PanelLeft /> Toggle sidebar <CommandShortcut>⌘\</CommandShortcut>
            </CommandItem>
            {busy && (
              <CommandItem onSelect={run(() => stop())}>
                <Square /> Stop the agent <CommandShortcut>Esc</CommandShortcut>
              </CommandItem>
            )}
            <CommandItem onSelect={run(actions.settings)}>
              <Settings /> Settings <CommandShortcut>⌘,</CommandShortcut>
            </CommandItem>
          </CommandGroup>
          {projects.length > 0 && (
            <>
              <CommandSeparator />
              <CommandGroup heading="Projects">
                {projects.map((p) => (
                  <CommandItem key={p.id} value={`project ${p.name} ${p.folder_path}`} onSelect={run(() => openProject(p.folder_path))}>
                    <FolderOpen /> {p.name}
                  </CommandItem>
                ))}
              </CommandGroup>
            </>
          )}
          {chats.length > 0 && (
            <>
              <CommandSeparator />
              <CommandGroup heading="Sessions">
                {chats.slice(0, 60).map((c) => (
                  <CommandItem key={c.id} value={`${c.title ?? ""} ${nameOf(c.workspace_dir)} ${c.id}`} onSelect={run(() => openChat(c))}>
                    <StatusDot state={live[c.id] ? "running" : "idle"} />
                    <span className="min-w-0 flex-1 truncate">{c.title || "New session"}</span>
                    <span className="shrink-0 text-[11px] text-muted-foreground">{nameOf(c.workspace_dir)}</span>
                    <CommandShortcut className="tracking-normal">{relTime(c.updated_at)}</CommandShortcut>
                  </CommandItem>
                ))}
              </CommandGroup>
            </>
          )}
        </CommandList>
      </Command>
    </CommandDialog>
  );
}
