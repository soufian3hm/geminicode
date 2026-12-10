"use client";

import * as React from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { AnimatePresence, motion } from "motion/react";
import { Check, ChevronDown, Copy, FileCode2, Folder, Pencil, RotateCcw, ListTree, Square, TerminalSquare, TriangleAlert, Wrench, Zap } from "lucide-react";
import { cn } from "@/lib/utils";
import type { Message } from "@/lib/api";
import { type LiveTurn, useStore } from "@/lib/store";
import { AssistantProse, UserMessage } from "./thread";
import { BrandMark } from "./sidebar";

const spring = { type: "spring", stiffness: 420, damping: 36 } as const;

/* ---------- message parsing ---------- */

interface PlanFile { path: string; purpose?: string }
interface Plan { name?: string; files: PlanFile[] }

function parsePlan(content: string): Plan | null {
  const t = content.trim().replace(/^```(?:json)?\s*/, "").replace(/\s*```$/, "");
  if (!t.startsWith("{") || !t.includes('"files"')) return null;
  try {
    const v: unknown = JSON.parse(t);
    if (v && typeof v === "object" && Array.isArray((v as { files?: unknown }).files)) {
      const o = v as { name?: unknown; files: unknown[] };
      const files = o.files
        .map((f): PlanFile | null => {
          if (!f || typeof f !== "object") return null;
          const r = f as { path?: unknown; purpose?: unknown };
          return { path: String(r.path ?? ""), purpose: r.purpose ? String(r.purpose) : undefined };
        })
        .filter((f): f is PlanFile => !!f && !!f.path);
      return { name: typeof o.name === "string" ? o.name : undefined, files };
    }
  } catch {}
  return null;
}

interface ToolMeta { tool?: string; success?: boolean }
function toolMeta(m: Message): ToolMeta {
  try {
    const v: unknown = JSON.parse(m.tool_meta_json || "{}");
    return v && typeof v === "object" ? (v as ToolMeta) : {};
  } catch {
    return {};
  }
}

/** Strips agent plumbing (tool calls, raw file bodies) so the reader sees prose. */
function cleanProse(md: string): { text: string; files: string[] } {
  const files: string[] = [];
  let text = md.replace(/<tool_call>[\s\S]*?<\/tool_call>/g, "");
  text = text.replace(/<(?:file|artifact)\b[^>]*\bpath\s*=\s*["']([^"']+)["'][^>]*>[\s\S]*?<\/(?:file|artifact)>/g, (_m, p: string) => {
    files.push(p);
    return "";
  });
  text = text.replace(/<project_blueprint>[\s\S]*?<\/project_blueprint>/g, "");
  return { text: text.trim(), files };
}

type Item =
  | { kind: "user"; m: Message }
  | { kind: "assistant"; m: Message }
  | { kind: "work"; id: string; steps: { label: string; ok: boolean; detail?: string; icon: "plan" | "tool" | "file" }[] };

function toItems(messages: Message[]): Item[] {
  const out: Item[] = [];
  const work = () => {
    const last = out[out.length - 1];
    if (last?.kind === "work") return last;
    const w: Item = { kind: "work", id: `w-${out.length}`, steps: [] };
    out.push(w);
    return w;
  };
  for (const m of messages) {
    if (m.role === "user") {
      out.push({ kind: "user", m });
      continue;
    }
    if (m.role === "tool") {
      const meta = toolMeta(m);
      work().steps.push({ label: meta.tool ?? "workspace", ok: meta.success !== false, detail: m.content, icon: "tool" });
      continue;
    }
    const plan = parsePlan(m.content);
    if (plan) {
      work().steps.push({ label: `Plan${plan.name ? ` · ${plan.name}` : ""} · ${plan.files.length} files`, ok: true, detail: plan.files.map((f) => `${f.path}${f.purpose ? ` · ${f.purpose}` : ""}`).join("\n"), icon: "plan" });
      continue;
    }
    const { text, files } = cleanProse(m.content);
    if (files.length) work().steps.push({ label: `Wrote ${files.length} file${files.length === 1 ? "" : "s"}`, ok: true, detail: files.join("\n"), icon: "file" });
    if (text) out.push({ kind: "assistant", m: { ...m, content: text } });
  }
  return out;
}

/* ---------- message actions ---------- */

function ActionBtn({ onClick, icon, label, disabled }: { onClick: () => void; icon: React.ReactNode; label: string; disabled?: boolean }) {
  return (
    <button
      onClick={onClick}
      disabled={disabled}
      className="inline-flex h-7 items-center gap-1.5 rounded-md px-2 text-[12px] text-faint transition-colors hover:bg-white/[0.05] hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring/60 focus-visible:outline-none active:scale-[0.97] disabled:pointer-events-none disabled:opacity-40"
    >
      {icon}
      {label}
    </button>
  );
}

function useCopy(text: string) {
  const [done, setDone] = React.useState(false);
  const copy = () => {
    navigator.clipboard.writeText(text).then(
      () => {
        setDone(true);
        setTimeout(() => setDone(false), 1400);
      },
      () => {},
    );
  };
  return { done, copy };
}

function UserTurn({ m, busy }: { m: Message; busy: boolean }) {
  const { retry, edit } = useStore();
  const [editing, setEditing] = React.useState(false);
  const [draft, setDraft] = React.useState(m.content);
  const { done, copy } = useCopy(m.content);
  const local = m.id.startsWith("local-");
  const save = () => {
    const v = draft.trim();
    if (!v) return;
    setEditing(false);
    edit(m.id, v);
  };

  if (editing) {
    return (
      <div className="flex justify-end">
        <div className="w-[min(100%,560px)] rounded-2xl border border-brand/40 bg-white/[0.04] p-2">
          <textarea
            autoFocus
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter" && (e.metaKey || e.ctrlKey)) { e.preventDefault(); save(); }
              else if (e.key === "Escape") setEditing(false);
            }}
            rows={Math.min(10, Math.max(2, draft.split("\n").length))}
            className="block w-full resize-none bg-transparent px-2 py-1 text-[14px] leading-relaxed focus:outline-none"
          />
          <div className="flex justify-end gap-1.5 pt-1">
            <button onClick={() => setEditing(false)} className="h-7 rounded-md px-2.5 text-[12px] text-muted-foreground hover:bg-white/[0.05]">Cancel</button>
            <button onClick={save} className="h-7 rounded-md bg-foreground px-2.5 text-[12px] font-medium text-background hover:opacity-90">Save and resend</button>
          </div>
        </div>
      </div>
    );
  }
  return (
    <div className="group/turn">
      <UserMessage long={m.content.length > 320}>
        <span className="whitespace-pre-wrap">{m.content}</span>
      </UserMessage>
      <div className="mt-1 flex justify-end gap-0.5 opacity-0 transition-opacity group-hover/turn:opacity-100 focus-within:opacity-100">
        <ActionBtn icon={<Pencil className="size-3.5" />} label="Edit" onClick={() => { setDraft(m.content); setEditing(true); }} disabled={busy || local} />
        <ActionBtn icon={<RotateCcw className="size-3.5" />} label="Retry" onClick={() => retry(m.id)} disabled={busy || local} />
        <ActionBtn icon={done ? <Check className="size-3.5" /> : <Copy className="size-3.5" />} label={done ? "Copied" : "Copy"} onClick={copy} />
      </div>
    </div>
  );
}

function AssistantTurn({ m }: { m: Message }) {
  const { done, copy } = useCopy(m.content);
  return (
    <motion.div initial={{ opacity: 0, y: 6 }} animate={{ opacity: 1, y: 0 }} transition={spring} className="group/turn">
      <Markdown text={m.content} />
      <div className="mt-1 flex gap-0.5 opacity-0 transition-opacity group-hover/turn:opacity-100 focus-within:opacity-100">
        <ActionBtn icon={done ? <Check className="size-3.5" /> : <Copy className="size-3.5" />} label={done ? "Copied" : "Copy"} onClick={copy} />
        {m.model_used && <span className="self-center px-1 text-[11px] text-faint">{m.model_used}</span>}
      </div>
    </motion.div>
  );
}

/* ---------- blocks ---------- */

function WorkGroup({ steps }: { steps: Extract<Item, { kind: "work" }>["steps"] }) {
  const [open, setOpen] = React.useState(false);
  const failed = steps.filter((s) => !s.ok).length;
  return (
    <div className="overflow-hidden rounded-xl border border-white/[0.07] bg-card/60">
      <button
        onClick={() => setOpen((v) => !v)}
        aria-expanded={open}
        className="flex w-full items-center gap-3 px-3.5 py-2.5 text-left text-[13px] text-muted-foreground transition-colors hover:bg-white/[0.025] focus-visible:ring-2 focus-visible:ring-ring/50 focus-visible:outline-none focus-visible:ring-inset"
      >
        <span className={cn("grid size-5 shrink-0 place-items-center rounded-full", failed ? "bg-warn/15 text-warn" : "bg-ok/15 text-ok")}>
          {failed ? <TriangleAlert className="size-3" /> : <Check className="size-3" strokeWidth={2.6} />}
        </span>
        <span className="min-w-0 flex-1 truncate">
          Work log <span className="text-faint">· {steps.length} step{steps.length === 1 ? "" : "s"}{failed ? ` · ${failed} failed` : ""}</span>
        </span>
        <motion.span animate={{ rotate: open ? 180 : 0 }} transition={spring}>
          <ChevronDown className="size-4 text-faint" />
        </motion.span>
      </button>
      <AnimatePresence initial={false}>
        {open && (
          <motion.ol initial={{ height: 0 }} animate={{ height: "auto" }} exit={{ height: 0 }} transition={spring} className="overflow-hidden border-t border-white/[0.06]">
            {steps.map((s, i) => (
              <Step key={i} {...s} />
            ))}
          </motion.ol>
        )}
      </AnimatePresence>
    </div>
  );
}

function Step({ label, ok, detail, icon }: { label: string; ok: boolean; detail?: string; icon: "plan" | "tool" | "file" }) {
  const [open, setOpen] = React.useState(false);
  const Icon = icon === "plan" ? ListTree : icon === "file" ? FileCode2 : ok ? Wrench : TriangleAlert;
  return (
    <li className="px-3.5">
      <button onClick={() => detail && setOpen((v) => !v)} className="flex w-full items-center gap-3 py-1.5 text-left text-[12.5px]">
        <span className={cn("grid size-5 shrink-0 place-items-center rounded-md border border-white/[0.06] bg-white/[0.03] text-muted-foreground", !ok && "text-warn")}>
          <Icon className="size-3" />
        </span>
        <span className="min-w-0 flex-1 truncate text-foreground/85">{label}</span>
        {detail && <ChevronDown className={cn("size-3.5 text-faint transition-transform", open && "rotate-180")} />}
      </button>
      {open && detail && (
        <pre className="mb-2 ml-8 max-h-64 overflow-auto rounded-lg border border-white/[0.06] bg-black/30 p-2.5 font-mono text-[11px] leading-relaxed whitespace-pre-wrap text-muted-foreground">
          {detail.slice(0, 6000)}
        </pre>
      )}
    </li>
  );
}

function Markdown({ text }: { text: string }) {
  return (
    <AssistantProse>
      <div className="[&_a]:text-brand [&_a]:underline-offset-2 hover:[&_a]:underline [&_h1]:text-[16px] [&_h1]:font-semibold [&_h2]:text-[15px] [&_h2]:font-semibold [&_h3]:text-[14px] [&_h3]:font-semibold [&_ol]:list-decimal [&_ol]:space-y-1.5 [&_ol]:pl-5 [&_p]:my-2 [&_pre]:my-3 [&_pre]:overflow-x-auto [&_pre]:rounded-lg [&_pre]:border [&_pre]:border-white/[0.07] [&_pre]:bg-black/30 [&_pre]:p-3 [&_pre_code]:border-0 [&_pre_code]:bg-transparent [&_pre_code]:p-0 [&_pre_code]:text-foreground/90 [&_table]:my-3 [&_table]:w-full [&_table]:text-[13px] [&_td]:border-t [&_td]:border-white/[0.06] [&_td]:px-2 [&_td]:py-1.5 [&_th]:px-2 [&_th]:py-1.5 [&_th]:text-left [&_th]:font-medium">
        <ReactMarkdown remarkPlugins={[remarkGfm]}>{text}</ReactMarkdown>
      </div>
    </AssistantProse>
  );
}

function elapsedLabel(from: number, now: number) {
  const s = Math.max(0, Math.floor((now - from) / 1000));
  return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
}

export function LiveCard({ live, onStop }: { live: LiveTurn; onStop: () => void }) {
  const [now, setNow] = React.useState(() => Date.now());
  React.useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  const ph = live.phase;
  const pct = ph ? Math.min(100, Math.max(2, ph.pct)) : undefined;
  const lastSteps = live.steps.slice(-4);
  const { text: rawText } = cleanProse(live.text);
  // Streamed replies during builds are mostly code: show which files, not the code itself.
  const writing = Array.from(live.text.matchAll(/(?:path\s*=\s*["']|^#{1,4}\s*`?|^\*\*`?)([\w./[\]@-]+\.[a-z]{1,5})/gim), (x) => x[1]);
  const codeHeavy = (rawText.match(/```/g)?.length ?? 0) >= 2 || writing.length > 0;
  const text = codeHeavy ? "" : rawText;
  const currentFile = writing[writing.length - 1];
  // Hyper Build runs (blueprint, file waves, verify, repair) report phases with file counts
  const hyper = !!ph && (ph.filesTotal > 0 || /blueprint|synthesiz|repair|re-checking|debugging|verif/i.test(ph.title));

  return (
    <motion.div
      layout
      initial={{ opacity: 0, y: 8 }}
      animate={{ opacity: 1, y: 0 }}
      exit={{ opacity: 0, y: -4 }}
      transition={spring}
      className={cn(
        "relative rounded-xl p-3.5",
        hyper ? "hyper-ring is-running border border-transparent bg-card" : "overflow-hidden border border-brand/25 bg-gradient-to-b from-brand/[0.07] to-transparent",
      )}
    >
      <div className="flex items-center gap-2.5 text-[13px]">
        <span className="relative flex size-2 shrink-0">
          <span className="absolute inline-flex size-full animate-ping rounded-full bg-brand opacity-60" />
          <span className="relative inline-flex size-2 rounded-full bg-brand" />
        </span>
        {hyper && (
          <span className="flex shrink-0 items-center gap-1 rounded-full border border-white/[0.08] bg-white/[0.03] px-1.5 py-0.5 text-[10.5px] font-semibold tracking-wide uppercase">
            <Zap className="size-2.5 fill-[oklch(0.88_0.13_85)] text-[oklch(0.88_0.13_85)]" />
            <span className="hyper-text">Hyper</span>
          </span>
        )}
        <span className="min-w-0 truncate font-medium">{ph?.title || (text ? "Writing" : "Thinking")}</span>
        {ph && ph.filesTotal > 0 && (
          <span className="shrink-0 text-faint tabular-nums">
            {ph.filesDone} of {ph.filesTotal}
          </span>
        )}
        <span className="ml-auto shrink-0 text-[12px] text-faint tabular-nums">{elapsedLabel(live.startedAt, now)}</span>
        <button onClick={onStop} className="inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md border border-white/[0.09] bg-white/[0.04] px-2 text-[12px] text-muted-foreground transition-colors hover:bg-white/[0.08] hover:text-foreground active:scale-[0.97]">
          <Square className="size-3 fill-current" /> Stop
        </button>
      </div>
      {pct !== undefined && (
        <div className="mt-3 h-[3px] overflow-hidden rounded-full bg-white/[0.06]">
          <motion.div
            className={cn("h-full origin-left rounded-full", hyper ? "hyper-bar" : "bg-gradient-to-r from-[oklch(0.7_0.15_275)] to-[oklch(0.72_0.16_300)]")}
            animate={{ scaleX: pct / 100 }}
            transition={{ type: "spring", stiffness: 120, damping: 24 }}
          />
        </div>
      )}
      {ph?.detail && <p className="mt-2 truncate text-[12px] text-muted-foreground">{ph.detail}</p>}
      {lastSteps.length > 0 && (
        <ul className="mt-2.5 space-y-1">
          {lastSteps.map((s) => (
            <li key={`${s.step}-${s.tool}`} className="flex items-center gap-2 text-[12px]">
              <span className={cn("size-1.5 shrink-0 rounded-full", s.ok === undefined ? "animate-pulse bg-brand" : s.ok ? "bg-ok" : "bg-warn")} />
              <span className="shrink-0 font-mono text-foreground/85">{s.tool}</span>
              <span className="min-w-0 truncate font-mono text-faint">{s.args}</span>
            </li>
          ))}
        </ul>
      )}
      {codeHeavy && (
        <div className="mt-2 flex items-center gap-2 text-[12px] text-muted-foreground">
          <FileCode2 className="size-3.5 shrink-0 text-brand" />
          <span className="truncate">
            {currentFile ? <>Writing <span className="font-mono text-foreground/90">{currentFile}</span></> : "Writing code"}
          </span>
          <span className="ml-auto shrink-0 font-mono text-[11px] text-faint tabular-nums">{(live.text.length / 1000).toFixed(1)}k chars</span>
        </div>
      )}
      {live.terminal && (
        <div className="mt-2 flex items-center gap-2 truncate rounded-md bg-black/30 px-2 py-1 font-mono text-[11px] text-muted-foreground">
          <TerminalSquare className="size-3 shrink-0" />
          <span className="truncate">{live.terminal}</span>
        </div>
      )}
      {text && (
        <div className="mt-3 max-h-72 overflow-y-auto border-t border-white/[0.06] pt-3">
          <Markdown text={text} />
        </div>
      )}
    </motion.div>
  );
}

function EmptyState() {
  const { config, projects, pickFolder } = useStore();
  const project = projects.find((p) => p.folder_path === config?.workspace_dir);
  return (
    <div className="mx-auto flex w-full max-w-[760px] flex-1 flex-col px-4 pt-6 pb-60 sm:px-7">
      <div className="relative flex min-h-[300px] flex-1 items-center justify-center overflow-hidden rounded-xl bg-black/25 [background-image:linear-gradient(oklch(1_0_0/0.035)_1px,transparent_1px),linear-gradient(90deg,oklch(1_0_0/0.035)_1px,transparent_1px)] [background-position:center] [background-size:44px_44px]">
        <div className="pointer-events-none absolute inset-0 bg-[radial-gradient(ellipse_at_center,transparent_20%,var(--background)_78%)]" />
        <motion.div initial={{ opacity: 0, scale: 0.94 }} animate={{ opacity: 1, scale: 1 }} transition={spring} className="relative text-[oklch(0.5_0.05_277/0.55)]">
          <BrandMark className="size-36" />
        </motion.div>
        <div className="absolute bottom-3 left-3 flex items-center gap-1.5">
          <button onClick={() => pickFolder()} className="flex h-7 items-center gap-1.5 rounded-md border border-white/[0.08] bg-background/80 px-2.5 text-[12px] text-foreground/85 backdrop-blur transition-colors hover:bg-white/[0.06]">
            <Folder className="size-3.5 text-muted-foreground" />
            {project?.name ?? "Choose a folder"}
          </button>
        </div>
      </div>
    </div>
  );
}

export function Conversation() {
  const { messages, activeChatId, live, stop, ready, error } = useStore();
  const items = React.useMemo(() => toItems(messages), [messages]);
  const turn = activeChatId ? live[activeChatId] : undefined;
  const endRef = React.useRef<HTMLDivElement>(null);
  const scroller = React.useRef<HTMLDivElement>(null);

  // Follow new content only when the reader is already near the bottom.
  React.useEffect(() => {
    const el = scroller.current;
    if (!el) return;
    if (el.scrollHeight - el.scrollTop - el.clientHeight < 240) endRef.current?.scrollIntoView({ block: "end" });
  }, [items.length, turn?.text, turn?.steps.length, turn?.phase?.pct]);
  React.useEffect(() => {
    endRef.current?.scrollIntoView({ block: "end" });
  }, [activeChatId]);

  if (!ready) {
    return (
      <div className="mx-auto w-full max-w-[760px] space-y-4 px-4 pt-10 sm:px-7">
        {[70, 100, 55].map((w, i) => (
          <div key={i} className="h-16 animate-pulse rounded-xl bg-white/[0.03]" style={{ width: `${w}%`, marginLeft: i === 0 ? "auto" : undefined }} />
        ))}
      </div>
    );
  }
  if (error) {
    return <div className="mx-auto mt-24 max-w-md rounded-xl border border-warn/30 bg-warn/5 p-4 text-[13px] text-warn">Can&apos;t reach GeminiCode: {error}</div>;
  }

  return (
    <div ref={scroller} className="min-h-0 flex-1 overflow-y-auto">
      {items.length === 0 && !turn ? (
        <div className="flex h-full flex-col">
        <EmptyState />
        </div>
      ) : (
        <div className="mx-auto flex max-w-[760px] flex-col gap-5 px-4 pt-8 pb-56 sm:px-7">
          {items.map((it) =>
            it.kind === "user" ? (
              <UserTurn key={it.m.id} m={it.m} busy={!!turn} />
            ) : it.kind === "work" ? (
              <WorkGroup key={it.id} steps={it.steps} />
            ) : (
              <AssistantTurn key={it.m.id} m={it.m} />
            ),
          )}
          <AnimatePresence>{turn && <LiveCard key="live" live={turn} onStop={stop} />}</AnimatePresence>
          <div ref={endRef} />
        </div>
      )}
    </div>
  );
}
