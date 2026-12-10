import { z } from "zod";

/* Schemas mirror the Rust server's JSON (src/server.rs, src/state.rs). Unknown fields are ignored,
   optional ones are tolerated, so a server update never blanks the UI. */

export const Thinking = z.string();

export const Account = z.object({
  id: z.string(),
  email: z.string().nullish(),
  label: z.string().nullish(),
  plan_tier: z.string().nullish(),
  auth: z.string().nullish(),
  active: z.boolean().nullish(),
  rate_limited_count: z.number().nullish(),
  unlocked_models_count: z.number().nullish(),
});
export type Account = z.infer<typeof Account>;

export const Model = z.object({
  id: z.string(),
  menu_title: z.string().nullish(),
  pill_label: z.string().nullish(),
  model_tag: z.string().nullish(),
  selected: z.boolean().nullish(),
  availability: z.object({ state: z.string() }).partial().nullish(),
});
export type Model = z.infer<typeof Model>;

export const Project = z.object({
  id: z.string(),
  name: z.string(),
  folder_path: z.string(),
  stack: z.string().nullish(),
  updated_at: z.string().nullish(),
  last_chat_id: z.string().nullish(),
});
export type Project = z.infer<typeof Project>;

export const Config = z.object({
  active_account_id: z.string(),
  active_model_id: z.string(),
  thinking_level: Thinking,
  agent_mode: z.boolean(),
  hyper_build_mode: z.boolean(),
  auto_approve_commands: z.boolean().nullish(),
  auto_escalate_model: z.boolean().nullish(),
  auto_fallback_on_rate_limit: z.boolean().nullish(),
  embedded_browser_visible: z.boolean().nullish(),
  workspace_dir: z.string(),
  projects_root_dir: z.string().nullish(),
});
export type Config = z.infer<typeof Config>;

export const Server = z.object({
  workspace_dir: z.string(),
  url: z.string().nullish(),
  port: z.number().nullish(),
  pid: z.number().nullish(),
});
export type Server = z.infer<typeof Server>;

export const State = z.object({
  config: Config,
  accounts: z.array(Account),
  active_account_id: z.string().nullish(),
  auth: z.string().nullish(),
  models: z.array(Model).default([]),
  projects: z.array(Project).default([]),
  running_servers: z.array(Server).default([]),
  supported_thinking: z.array(Thinking).default([]),
});
export type State = z.infer<typeof State>;

export const Chat = z.object({
  id: z.string(),
  title: z.string().nullish(),
  workspace_dir: z.string().nullish(),
  updated_at: z.string().nullish(),
  created_at: z.string().nullish(),
});
export type Chat = z.infer<typeof Chat>;

export const Message = z.object({
  id: z.string(),
  role: z.string(),
  content: z.string(),
  created_at: z.string().nullish(),
  model_used: z.string().nullish(),
  thinking_text: z.string().nullish(),
  tool_meta_json: z.string().nullish(),
});
export type Message = z.infer<typeof Message>;

export const ChatDetail = z.object({
  chat: Chat.nullish(),
  messages: z.array(Message).default([]),
  estimated_tokens: z.number().nullish(),
  workspace_dir: z.string().nullish(),
});

export const DevStatus = z.object({
  available: z.boolean().nullish(),
  visible: z.boolean().nullish(),
  url: z.string().nullish(),
  title: z.string().nullish(),
  loading: z.boolean().nullish(),
});
export type DevStatus = z.infer<typeof DevStatus>;

export class ApiError extends Error {}

async function call<T>(path: string, schema: z.ZodType<T>, method = "GET", body?: unknown): Promise<T> {
  const res = await fetch(path, {
    method,
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) throw new ApiError(text || `${res.status} ${res.statusText}`);
  const json: unknown = text ? JSON.parse(text) : {};
  const parsed = schema.safeParse(json);
  if (!parsed.success) throw new ApiError(`Unexpected reply from ${path}: ${parsed.error.issues[0]?.message ?? "invalid"}`);
  return parsed.data;
}

const Any = z.unknown();
const WithConfig = z.object({
  config: Config.nullish(),
  projects: z.array(Project).nullish(),
  chat: Chat.nullish(),
  cancelled: z.boolean().nullish(),
  ok: z.boolean().nullish(),
});

export const api = {
  state: () => call("/api/state", State),
  chats: () => call("/api/chats", z.object({ chats: z.array(Chat) })),
  chat: (id: string) => call(`/api/chats/${id}`, ChatDetail),
  newChat: () => call("/api/chats", z.object({ chat: Chat }), "POST", {}),
  renameChat: (id: string, title: string) => call(`/api/chats/${id}`, Any, "PATCH", { title }),
  deleteChat: (id: string) => call(`/api/chats/${id}`, Any, "DELETE"),
  send: (id: string, prompt: string) => call(`/api/chats/${id}/send`, Any, "POST", { prompt, attachments: [] }),
  retry: (id: string, message_id: string) => call(`/api/chats/${id}/retry`, Any, "POST", { message_id, mode: "try_again" }),
  edit: (id: string, message_id: string, prompt: string) => call(`/api/chats/${id}/edit`, Any, "POST", { message_id, prompt }),
  stop: () => call("/api/stop", Any, "POST", {}),
  config: (patch: Partial<Config>) => call("/api/config", Any, "POST", patch),
  pickFolder: () => call("/api/workspace/pick", WithConfig, "POST"),
  openProject: (folder_path: string) => call("/api/projects", WithConfig, "POST", { folder_path }),
  selectAccount: (id: string) => call(`/api/accounts/${id}/select`, Any, "POST", {}),
  addAccount: () => call("/api/accounts", Any, "POST", { open_login: true }),
  stopServer: (workspace_dir: string) => call("/api/servers/stop", Any, "POST", { workspace_dir }),
  showChrome: (visible: boolean) => call("/api/browser/visibility", Any, "POST", { visible, target: "chrome" }),
  dev: (action: string, extra: { url?: string; rect?: [number, number, number, number] | null } = {}) =>
    call("/api/devbrowser", Any, "POST", { action, ...extra }),
  devStatus: () => call("/api/devbrowser", z.object({ status: DevStatus.nullish() })),
};
