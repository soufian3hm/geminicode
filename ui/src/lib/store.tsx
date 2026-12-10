"use client";

import * as React from "react";
import { toast } from "sonner";
import { api, type Account, type Chat, type Config, type DevStatus, type Message, type Model, type Project, type Server } from "./api";

export interface LiveStep {
  step: number;
  tool: string;
  args: string;
  ok?: boolean;
}

export interface LiveTurn {
  phase?: { title: string; detail: string; pct: number; filesDone: number; filesTotal: number };
  text: string;
  steps: LiveStep[];
  terminal?: string;
  startedAt: number;
}

interface Store {
  ready: boolean;
  error?: string;
  config?: Config;
  accounts: Account[];
  models: Model[];
  thinkingLevels: string[];
  projects: Project[];
  chats: Chat[];
  servers: Server[];
  activeChatId?: string;
  messages: Message[];
  tokens: number;
  live: Record<string, LiveTurn>;
  dev: DevStatus;
  agentDriving: boolean;
}

type Actions = {
  selectChat: (id: string) => Promise<void>;
  newChat: () => Promise<void>;
  send: (prompt: string) => Promise<void>;
  stop: () => Promise<void>;
  retry: (messageId: string) => Promise<void>;
  edit: (messageId: string, prompt: string) => Promise<void>;
  setConfig: (patch: Partial<Config>) => Promise<void>;
  openProject: (folder: string) => Promise<void>;
  pickFolder: () => Promise<void>;
  selectAccount: (id: string) => Promise<void>;
  refresh: () => Promise<void>;
};

const Ctx = React.createContext<(Store & Actions) | null>(null);

export function useStore() {
  const v = React.useContext(Ctx);
  if (!v) throw new Error("useStore outside <StoreProvider>");
  return v;
}

const initial: Store = {
  ready: false,
  accounts: [],
  models: [],
  thinkingLevels: [],
  projects: [],
  chats: [],
  servers: [],
  messages: [],
  tokens: 0,
  live: {},
  dev: {},
  agentDriving: false,
};

/* Each chat remembers its own browser page and whether the pane was open. */
type ChatBrowser = { url: string; open: boolean };
const BROWSERS_KEY = "gc.chatBrowsers";
function readBrowsers(): Record<string, ChatBrowser> {
  try {
    const v: unknown = JSON.parse(localStorage.getItem(BROWSERS_KEY) || "{}");
    return v && typeof v === "object" ? (v as Record<string, ChatBrowser>) : {};
  } catch {
    return {};
  }
}
function saveBrowser(chat: string, b: ChatBrowser) {
  const all = readBrowsers();
  all[chat] = b;
  localStorage.setItem(BROWSERS_KEY, JSON.stringify(all));
}
let switchingUntil = 0;
/** Puts the shared native browser into the state this chat left it in. */
function restoreBrowser(chat: string) {
  switchingUntil = Date.now() + 1500;
  const b = readBrowsers()[chat];
  if (b?.open && b.url) api.dev("navigate", { url: b.url }).catch(() => {});
  else api.dev("hide").catch(() => {});
}

const fail = (e: unknown) => toast.error(e instanceof Error ? e.message : String(e));

export function StoreProvider({ children }: { children: React.ReactNode }) {
  const [s, setS] = React.useState<Store>(initial);
  const activeRef = React.useRef<string | undefined>(undefined);
  const drivingTimer = React.useRef<ReturnType<typeof setTimeout> | undefined>(undefined);

  const patch = React.useCallback((p: Partial<Store> | ((st: Store) => Partial<Store>)) => {
    setS((st) => ({ ...st, ...(typeof p === "function" ? p(st) : p) }));
  }, []);

  const loadChat = React.useCallback(
    async (id: string) => {
      const d = await api.chat(id);
      if (activeRef.current !== id) return;
      patch({ messages: d.messages, tokens: d.estimated_tokens ?? 0 });
    },
    [patch],
  );

  const refresh = React.useCallback(async () => {
    const [st, ch] = await Promise.all([api.state(), api.chats()]);
    patch({
      ready: true,
      error: undefined,
      config: st.config,
      accounts: st.accounts,
      models: st.models,
      thinkingLevels: st.supported_thinking,
      projects: st.projects,
      servers: st.running_servers,
      chats: ch.chats,
    });
    return { st, ch };
  }, [patch]);

  /* boot */
  React.useEffect(() => {
    let alive = true;
    (async () => {
      try {
        const { st, ch } = await refresh();
        const ws = st.config.workspace_dir;
        const first = st.projects.find((p) => p.folder_path === ws)?.last_chat_id ?? ch.chats.find((c) => c.workspace_dir === ws)?.id ?? ch.chats[0]?.id;
        if (alive && first) {
          activeRef.current = first;
          patch({ activeChatId: first });
          await loadChat(first);
        }
        const dev = await api.devStatus().catch(() => ({ status: null }));
        if (alive && dev.status) patch({ dev: dev.status });
      } catch (e) {
        patch({ ready: true, error: e instanceof Error ? e.message : String(e) });
      }
    })();
    return () => {
      alive = false;
    };
  }, [refresh, loadChat, patch]);

  /* live events */
  React.useEffect(() => {
    let ws: WebSocket | undefined;
    let retry: ReturnType<typeof setTimeout> | undefined;
    let closed = false;
    let refreshQueued = false;
    const queueRefresh = () => {
      if (refreshQueued) return;
      refreshQueued = true;
      requestAnimationFrame(() => {
        refreshQueued = false;
        refresh().catch(() => {});
      });
    };
    // `start`: only events that mean a turn is running may create the live card. Side output
    // (dev-server log lines, late tool results) only updates a card that already exists.
    const setLive = (chat: string, f: (t: LiveTurn) => LiveTurn, start = true) =>
      patch((st) => {
        const cur = st.live[chat];
        if (!cur && !start) return {};
        return { live: { ...st.live, [chat]: f(cur ?? { text: "", steps: [], startedAt: Date.now() }) } };
      });
    const endLive = (chat?: string | null) =>
      patch((st) => {
        if (!chat) return { live: {} };
        const next = { ...st.live };
        delete next[chat];
        return { live: next };
      });

    const connect = () => {
      const proto = location.protocol === "https:" ? "wss:" : "ws:";
      ws = new WebSocket(`${proto}//${location.host}/ws`);
      ws.onmessage = (m) => {
        let e: Record<string, unknown>;
        try {
          e = JSON.parse(String(m.data));
        } catch {
          return;
        }
        const chat = typeof e.chat_id === "string" ? e.chat_id : undefined;
        switch (e.type) {
          case "chats_changed":
          case "server_ready":
            queueRefresh();
            break;
          case "accounts_updated":
          case "models_updated":
            queueRefresh();
            break;
          case "stream_delta":
            if (chat) setLive(chat, (t) => ({ ...t, text: String(e.full_text ?? "") }));
            break;
          case "build_phase":
            if (chat)
              setLive(chat, (t) => ({
                ...t,
                phase: {
                  title: String(e.title ?? ""),
                  detail: String(e.detail ?? ""),
                  pct: Number(e.progress_pct ?? 0),
                  filesDone: Number(e.files_done ?? 0),
                  filesTotal: Number(e.files_total ?? 0),
                },
              }));
            break;
          case "tool_execution_start": {
            const tool = String(e.tool_name ?? "");
            if (chat) setLive(chat, (t) => ({ ...t, steps: [...t.steps, { step: Number(e.step), tool, args: String(e.args_preview ?? "") }].slice(-40) }));
            if (tool.startsWith("browser_")) {
              patch({ agentDriving: true });
              clearTimeout(drivingTimer.current);
              drivingTimer.current = setTimeout(() => patch({ agentDriving: false }), 2500);
            }
            break;
          }
          case "tool_execution_result":
            if (chat)
              setLive(chat, (t) => ({
                ...t,
                steps: t.steps.map((x) => (x.step === Number(e.step) && x.tool === e.tool_name ? { ...x, ok: Boolean(e.success) } : x)),
              }), false);
            break;
          case "terminal_line":
            if (chat) setLive(chat, (t) => ({ ...t, terminal: String(e.line ?? "") }), false);
            break;
          case "assistant_message_complete":
            endLive(chat);
            if (chat && chat === activeRef.current) loadChat(chat).catch(fail);
            queueRefresh();
            break;
          case "chat_reloaded":
            if (chat && chat === activeRef.current) loadChat(chat).catch(() => {});
            break;
          case "turn_notice":
            toast(String(e.message ?? ""));
            break;
          case "rate_limit_notice":
            toast.warning(String(e.reason ?? "Rate limited"));
            break;
          case "error":
            endLive(chat);
            toast.error(String(e.message ?? "Error"));
            if (chat && chat === activeRef.current) loadChat(chat).catch(() => {});
            break;
          case "dev_browser_state": {
            const d = (e.status as DevStatus) ?? {};
            patch({ dev: d });
            // ignore the echo of our own restore while switching chats
            if (activeRef.current && Date.now() > switchingUntil) {
              const url = d.url && d.url !== "about:blank" ? d.url : "";
              saveBrowser(activeRef.current, { url, open: !!d.visible });
            }
            break;
          }
        }
      };
      ws.onclose = () => {
        if (!closed) retry = setTimeout(connect, 1200);
      };
    };
    connect();
    return () => {
      closed = true;
      clearTimeout(retry);
      ws?.close();
    };
  }, [patch, refresh, loadChat]);

  const actions: Actions = React.useMemo(
    () => ({
      refresh: async () => {
        await refresh().catch(fail);
      },
      selectChat: async (id) => {
        if (activeRef.current !== id) restoreBrowser(id);
        activeRef.current = id;
        patch({ activeChatId: id, messages: [] });
        await loadChat(id).catch(fail);
      },
      newChat: async () => {
        try {
          const r = await api.newChat();
          restoreBrowser(r.chat.id);
          activeRef.current = r.chat.id;
          patch({ activeChatId: r.chat.id, messages: [] });
          await refresh();
        } catch (e) {
          fail(e);
        }
      },
      send: async (prompt) => {
        let id = activeRef.current;
        try {
          if (!id) {
            const r = await api.newChat();
            id = r.chat.id;
            activeRef.current = id;
            patch({ activeChatId: id });
          }
          const chatId = id;
          patch((st) => ({
            messages: [...st.messages, { id: `local-${Date.now()}`, role: "user", content: prompt }],
            live: { ...st.live, [chatId]: { text: "", steps: [], startedAt: Date.now() } },
          }));
          await api.send(chatId, prompt);
        } catch (e) {
          if (id) patch((st) => { const n = { ...st.live }; delete n[id!]; return { live: n }; });
          fail(e);
        }
      },
      retry: async (messageId) => {
        const id = activeRef.current;
        if (!id) return;
        patch((st) => ({ live: { ...st.live, [id]: { text: "", steps: [], startedAt: Date.now() } } }));
        await api.retry(id, messageId).catch((e) => {
          patch((st) => { const n = { ...st.live }; delete n[id]; return { live: n }; });
          fail(e);
        });
      },
      edit: async (messageId, prompt) => {
        const id = activeRef.current;
        if (!id) return;
        patch((st) => ({
          messages: st.messages.map((m) => (m.id === messageId ? { ...m, content: prompt } : m)),
          live: { ...st.live, [id]: { text: "", steps: [], startedAt: Date.now() } },
        }));
        await api.edit(id, messageId, prompt).catch((e) => {
          patch((st) => { const n = { ...st.live }; delete n[id]; return { live: n }; });
          fail(e);
        });
      },
      stop: async () => {
        const id = activeRef.current;
        await api.stop().catch(fail);
        // Don't leave a "working" card up if the server's end-of-turn event is slow or lost.
        setTimeout(() => {
          patch((st) => {
            if (!id || !st.live[id]) return {};
            const n = { ...st.live };
            delete n[id];
            return { live: n };
          });
          if (id) loadChat(id).catch(() => {});
        }, 2500);
      },
      setConfig: async (p) => {
        patch((st) => (st.config ? { config: { ...st.config, ...p } } : {}));
        await api.config(p).catch(fail);
        await refresh().catch(() => {});
      },
      openProject: async (folder) => {
        try {
          const r = await api.openProject(folder);
          if (r.config) patch({ config: r.config, projects: r.projects ?? [] });
          await refresh();
          if (r.chat?.id) {
            activeRef.current = r.chat.id;
            patch({ activeChatId: r.chat.id, messages: [] });
            await loadChat(r.chat.id);
          }
        } catch (e) {
          fail(e);
        }
      },
      pickFolder: async () => {
        try {
          const r = await api.pickFolder();
          if (r.cancelled || r.ok === false) return;
          await refresh();
          if (r.chat?.id) {
            activeRef.current = r.chat.id;
            patch({ activeChatId: r.chat.id, messages: [] });
            await loadChat(r.chat.id);
          }
        } catch (e) {
          fail(e);
        }
      },
      selectAccount: async (id) => {
        try {
          await api.selectAccount(id);
          await refresh();
        } catch (e) {
          fail(e);
        }
      },
    }),
    [patch, refresh, loadChat],
  );

  const value = React.useMemo(() => ({ ...s, ...actions }), [s, actions]);
  return <Ctx.Provider value={value}>{children}</Ctx.Provider>;
}

/* helpers shared by components */
export function accountName(a?: Account) {
  return a?.email || a?.label || a?.id || "Account";
}

export function hueFor(text: string) {
  let h = 0;
  for (const ch of text) h = (h * 31 + ch.charCodeAt(0)) % 360;
  return h;
}

export function relTime(iso?: string | null) {
  if (!iso) return "";
  const s = (Date.now() - new Date(iso).getTime()) / 1000;
  if (s < 60) return "now";
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

export function shortPath(p?: string | null) {
  if (!p) return "";
  return p.replace(/^\/Users\/[^/]+/, "~");
}
