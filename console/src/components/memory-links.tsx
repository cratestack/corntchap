import { useMemo, type ReactNode } from "react";
import { AlertTriangle, ArrowDownLeft, FileCode2, Link2, Loader2, Plus, Replace, Unlink, X } from "lucide-react";
import { toast } from "sonner";
import type { MemoryLinkView, MemoryView, SymbolView, TaskView } from "@corntchap/api";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { VirtualCombobox } from "@/components/ui/virtual-combobox";
import { errorMessage } from "@/lib/api";
import { useProc, useProcCall } from "@/lib/data";
import { type ListSource } from "@/lib/listbox";
import { useMemoriesSource, useReposSource, useSymbolsSource, useTasksSource } from "@/lib/sources";
import { QUERY_DEBOUNCE_MS } from "@/lib/list-query";
import { useDebounced } from "@/lib/use-debounced";
import { useStoreValue } from "@/lib/use-store-value";
import { cn } from "@/lib/utils";
import { LabelChip, RepoChip, SectionLabel } from "./bits";

// ---------------------------------------------------------------- vocabulary

/** The relations, in the order they are listed. `out` words a memory's own links, `in` the links pointing at it. */
export const RELS = [
  { id: "relates_to", out: "Relates to", in: "Related by", hint: "joins memories and tasks that belong together" },
  { id: "about", out: "About", in: "Anchored here by", hint: "anchors it to a task or to code" },
  { id: "supersedes", out: "Replaces", in: "Replaced by", hint: "the older memory drops out of recall" },
  { id: "contradicts", out: "Contradicts", in: "Contradicted by", hint: "two memories disagree; both stay visible" },
  { id: "derived_from", out: "Derived from", in: "Source of", hint: "what it was drawn from" },
] as const;
type RelId = (typeof RELS)[number]["id"];
const relOf = (id: string) => RELS.find((r) => r.id === id);

type TargetType = "memory" | "task" | "code";
const TARGETS: { id: TargetType; label: string; rels: RelId[] }[] = [
  { id: "memory", label: "Memory", rels: ["relates_to", "supersedes", "contradicts", "derived_from"] },
  { id: "task", label: "Task", rels: ["relates_to", "about", "derived_from"] },
  { id: "code", label: "Code", rels: ["about", "derived_from"] },
];

/** Links grouped by relation, in the vocabulary's order (unknown relations last). */
export function groupLinks(links: readonly MemoryLinkView[]): { rel: string; links: MemoryLinkView[] }[] {
  const order = (r: string) => {
    const i = RELS.findIndex((x) => x.id === r);
    return i < 0 ? RELS.length : i;
  };
  const by = new Map<string, MemoryLinkView[]>();
  for (const l of links) by.set(l.rel, [...(by.get(l.rel) ?? []), l]);
  return [...by.entries()].sort((a, b) => order(a[0]) - order(b[0])).map(([rel, ls]) => ({ rel, links: ls }));
}

// ---------------------------------------------------------------- chips

const chip = "inline-flex max-w-full min-w-0 items-center gap-1 rounded-[5px] border border-foreground/25 bg-card px-1.5 py-px font-mono text-[11px] font-medium";
const chipButton = "hover:bg-muted focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none pointer-coarse:min-h-9 pointer-coarse:px-2.5";

/** `backend:src/a.rs::Outer::run` out of a spec, with its repository alias apart. */
function splitSpec(to: string): { repo: string | null; rest: string } {
  const body = to.replace(/^(file|symbol|repo|memory|task):/, "");
  const at = body.indexOf(":");
  return to.startsWith("file:") || to.startsWith("symbol:") ? { repo: body.slice(0, at), rest: body.slice(at + 1) } : { repo: null, rest: body };
}

/** One link's target as a chip: a memory or a task opens, a repository, file or symbol is shown by its names. */
export function TargetChip({ link, onMemory, onTask }: { link: MemoryLinkView; onMemory?: ((key: string) => void) | undefined; onTask?: ((id: string) => void) | undefined }) {
  const stale = link.stale ? "line-through decoration-destructive/70 opacity-80" : "";
  const flag = link.stale && <span className="font-sans text-[10.5px] font-normal text-destructive no-underline">gone</span>;
  switch (link.target_kind) {
    case "memory": {
      const key = link.memory ?? splitSpec(link.to).rest;
      return (
        <button type="button" data-kind="memory" onClick={() => onMemory?.(key)} className={cn(chip, chipButton, stale)} aria-label={`Memory ${link.title ?? key}`}>
          <Replace className="size-3 shrink-0 text-primary" aria-hidden="true" />
          <span className="truncate font-sans text-[12px] font-medium">{link.title ?? key}</span>
          <span className="shrink-0 text-muted-foreground">{key}</span>
        </button>
      );
    }
    case "task": {
      const id = link.task ?? splitSpec(link.to).rest;
      return (
        <button type="button" data-kind="task" onClick={() => onTask?.(id)} className={cn(chip, chipButton, stale)} aria-label={`Task ${id}`}>
          <Link2 className="size-3 shrink-0 text-primary" aria-hidden="true" /> {id}
        </button>
      );
    }
    case "repo":
      return (
        <span data-kind="repo" className={stale}>
          <RepoChip>{link.repo ?? splitSpec(link.to).rest}</RepoChip>
        </span>
      );
    default: {
      // file, directory, symbol
      const { repo, rest } = splitSpec(link.to);
      const isSymbol = link.target_kind === "symbol";
      return (
        <span data-kind={link.target_kind} className={cn(chip, stale)} title={link.to}>
          <FileCode2 className="size-3 shrink-0 text-primary" aria-hidden="true" />
          {repo && <span className="shrink-0 text-muted-foreground">{link.repo ?? repo}</span>}
          <span className="truncate">{isSymbol ? (link.symbol ?? rest) : (link.path ?? rest)}</span>
          {flag}
        </span>
      );
    }
  }
}

// ---------------------------------------------------------------- the list

interface LinkActions {
  onMemory?: ((key: string) => void) | undefined;
  onTask?: ((id: string) => void) | undefined;
  /** Present when the viewer may remove links. */
  onUnlink?: ((link: MemoryLinkView) => void) | undefined;
}

function LinkRow({ link, onMemory, onTask, onUnlink }: { link: MemoryLinkView } & LinkActions) {
  return (
    <li className="flex min-w-0 items-start gap-1.5">
      <div className="min-w-0 flex-1">
        <TargetChip link={link} onMemory={onMemory} onTask={onTask} />
        {link.note && <p className="mt-0.5 text-[12px] text-muted-foreground">{link.note}</p>}
      </div>
      {link.origin !== "manual" && link.origin !== "user" && link.origin !== "agent" && (
        <LabelChip className="shrink-0" >{link.origin}</LabelChip>
      )}
      {onUnlink && (
        <button
          type="button"
          aria-label={`Remove link to ${link.title ?? link.to}`}
          onClick={() => onUnlink(link)}
          className="grid size-6 shrink-0 place-items-center rounded-full text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none pointer-coarse:size-9"
        >
          <Unlink className="size-3.5" />
        </button>
      )}
    </li>
  );
}

function LinkGroups({ links, side, ...actions }: { links: readonly MemoryLinkView[]; side: "out" | "in" } & LinkActions) {
  return (
    <div className="space-y-3">
      {groupLinks(links).map((g) => (
        <section key={g.rel} aria-label={`${relOf(g.rel)?.[side] ?? g.rel}`} data-rel={g.rel}>
          <h4 className="mb-1.5 flex items-center gap-1.5 text-[12px] font-medium text-muted-foreground">
            {side === "in" && <ArrowDownLeft className="size-3" aria-hidden="true" />}
            {relOf(g.rel)?.[side] ?? g.rel}
            <span className="font-mono text-[10.5px]">{g.links.length}</span>
          </h4>
          <ul className="space-y-1.5">
            {g.links.map((l) => (
              <LinkRow key={l.id} link={l} {...actions} />
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}

type Linked = Pick<MemoryView, "key" | "links" | "linked_from" | "superseded_by" | "contradicts">;

/**
 * A memory's Links section: banners when it was replaced or is contradicted, its outgoing links and the ones pointing at
 * it, each group by relation. Pure: the add form comes in as `adder`, and the changes as callbacks.
 */
export function MemoryLinks({ memory: m, adder, ...actions }: { memory: Linked; adder?: ReactNode } & LinkActions) {
  const { onMemory } = actions;
  const none = m.links.length === 0 && m.linked_from.length === 0;
  return (
    <section aria-labelledby="mem-links" className="space-y-4">
      <SectionLabel>
        <span id="mem-links">Links</span>
      </SectionLabel>
      {m.superseded_by && (
        <div role="note" data-banner="superseded" className="flex items-start gap-2 rounded-lg border border-corn/60 bg-corn/10 p-3 text-[13px]">
          <Replace className="mt-0.5 size-4 shrink-0" aria-hidden="true" />
          <p className="min-w-0">
            Replaced by{" "}
            <button type="button" onClick={() => onMemory?.(m.superseded_by!)} className="font-mono font-bold underline-offset-2 hover:underline focus-visible:underline">
              {m.superseded_by}
            </button>
            . Recall skips this one; read the newer memory instead.
          </p>
        </div>
      )}
      {m.contradicts.length > 0 && (
        <div role="note" data-banner="contradicts" className="flex items-start gap-2 rounded-lg border border-destructive/40 bg-destructive/10 p-3 text-[13px]">
          <AlertTriangle className="mt-0.5 size-4 shrink-0 text-destructive" aria-hidden="true" />
          <p className="min-w-0">
            Disagrees with{" "}
            {m.contradicts.map((k, i) => (
              <span key={k}>
                {i > 0 && ", "}
                <button type="button" onClick={() => onMemory?.(k)} className="font-mono font-bold underline-offset-2 hover:underline focus-visible:underline">
                  {k}
                </button>
              </span>
            ))}
            . Both stay visible until one is replaced or fixed.
          </p>
        </div>
      )}
      {none ? <p className="text-[13px] text-muted-foreground">Nothing linked yet. Links tie it to the memories, tasks and code it is about, so recall finds it from there.</p> : null}
      {m.links.length > 0 && <LinkGroups links={m.links} side="out" {...actions} />}
      {m.linked_from.length > 0 && (
        <div className="space-y-3">
          <p className="text-[12px] text-muted-foreground">Linked from</p>
          <LinkGroups links={m.linked_from} side="in" {...actions} />
        </div>
      )}
      {adder}
    </section>
  );
}

// ---------------------------------------------------------------- add a link

export interface AddLinkProps {
  /** Memories to link to (without the one being edited). */
  memories: ListSource<MemoryView>;
  onMemoryQuery: (q: string) => void;
  tasks: ListSource<TaskView>;
  onTaskQuery: (q: string) => void;
  symbols: ListSource<SymbolView>;
  onSymbolQuery: (q: string) => void;
  /** The pot's repositories (aliases): code is searched in one. */
  repos: string[];
  repo: string | null;
  onRepo: (r: string | null) => void;
  busy?: boolean | undefined;
  /** Start with the form open (stories). */
  defaultOpen?: boolean | undefined;
  /** `to` is the target in link_memory's form (`memory:<key>`, `task:PAY-3`, `symbol:<repo>:<qual>`). */
  onAdd: (rel: string, to: string, note: string | null) => void;
}

const memKey = (m: MemoryView) => m.key;
const memText = (m: MemoryView) => `${m.title} (${m.key})`;
const taskKey = (t: TaskView) => t.id;
const taskText = (t: TaskView) => `${t.id} ${t.title}`;
const symKey = (s: SymbolView) => s.id;
const symText = (s: SymbolView) => s.name;

/** "Add link": what kind of target, the relation, the target picked from a searchable list. */
export function AddLinkForm(p: AddLinkProps) {
  const open = useStoreValue(!!p.defaultOpen);
  const type = useStoreValue<TargetType>("memory");
  const rel = useStoreValue<RelId>("relates_to");
  const memory = useStoreValue<string | null>(null);
  const task = useStoreValue<string | null>(null);
  const symbol = useStoreValue<string | null>(null);
  const target = TARGETS.find((t) => t.id === type.value)!;
  // the relation must fit the target: switching to one that lacks it picks the target's first
  const relValue: RelId = target.rels.includes(rel.value) ? rel.value : target.rels[0]!;
  const to = type.value === "memory" ? (memory.value && `memory:${memory.value}`) : type.value === "task" ? (task.value && `task:${task.value}`) : p.repo && symbol.value ? `symbol:${p.repo}:${symbol.value}` : null;

  if (!open.value)
    return (
      <Button variant="outline" size="sm" onClick={() => open.set(true)} className="h-8 pointer-coarse:h-11">
        <Plus /> Add link
      </Button>
    );

  return (
    <form
      aria-label="Add a link"
      onSubmit={(e) => {
        e.preventDefault();
        if (to) p.onAdd(relValue, to, null);
      }}
      className="space-y-3 rounded-lg border border-border bg-muted/30 p-3"
    >
      <div role="radiogroup" aria-label="Link to" className="grid grid-cols-3 gap-2">
        {TARGETS.map((t) => (
          <button
            key={t.id}
            type="button"
            role="radio"
            aria-checked={type.value === t.id}
            onClick={() => type.set(t.id)}
            className={cn(
              "min-h-9 rounded-lg border px-3 text-[13px] font-medium pointer-coarse:min-h-11",
              type.value === t.id ? "border-primary bg-primary/10" : "border-border bg-card text-muted-foreground hover:bg-muted/60",
            )}
          >
            {t.label}
          </button>
        ))}
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="link-rel">Relation</Label>
        <Select value={relValue} onValueChange={(v) => rel.set(v as RelId)}>
          <SelectTrigger id="link-rel" className="w-full">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {target.rels.map((id) => (
              <SelectItem key={id} value={id}>
                {relOf(id)!.out}
                <span className="text-muted-foreground"> · {relOf(id)!.hint}</span>
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {type.value === "memory" && (
        <div className="space-y-1.5">
          <Label htmlFor="link-memory">Memory</Label>
          <VirtualCombobox<MemoryView>
            id="link-memory"
            label="Memory to link"
            placeholder="Search the pantry"
            source={p.memories}
            onQuery={p.onMemoryQuery}
            itemKey={memKey}
            itemText={memText}
            value={memory.value}
            onChange={memory.set}
          />
        </div>
      )}
      {type.value === "task" && (
        <div className="space-y-1.5">
          <Label htmlFor="link-task">Task</Label>
          <VirtualCombobox<TaskView>
            id="link-task"
            label="Task to link"
            placeholder="Search tasks"
            source={p.tasks}
            onQuery={p.onTaskQuery}
            itemKey={taskKey}
            itemText={taskText}
            value={task.value}
            onChange={task.set}
          />
        </div>
      )}
      {type.value === "code" && (
        <>
          {p.repos.length > 1 && (
            <div className="space-y-1.5">
              <Label htmlFor="link-repo">Repository</Label>
              <Select value={p.repo ?? ""} onValueChange={(v) => p.onRepo(v || null)}>
                <SelectTrigger id="link-repo" className="w-full">
                  <SelectValue placeholder="Choose a repository" />
                </SelectTrigger>
                <SelectContent>
                  {p.repos.map((r) => (
                    <SelectItem key={r} value={r}>
                      {r}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </div>
          )}
          <div className="space-y-1.5">
            <Label htmlFor="link-symbol">Symbol</Label>
            <VirtualCombobox<SymbolView>
              id="link-symbol"
              label="Symbol to link"
              placeholder={p.repo ? "Type a function, type or file name" : "This pot has no repository"}
              disabled={!p.repo}
              source={p.symbols}
              onQuery={p.onSymbolQuery}
              itemKey={symKey}
              itemText={symText}
              renderItem={(s) => (
                <span className="flex min-w-0 flex-col">
                  <span className="truncate font-mono text-[12.5px] font-bold">
                    {s.name} <span className="font-sans text-[11px] font-normal text-muted-foreground">{s.kind}</span>
                  </span>
                  {s.path && <span className="truncate font-mono text-[11px] text-muted-foreground">{s.path}</span>}
                </span>
              )}
              value={symbol.value}
              onChange={symbol.set}
            />
            <p className="text-[12px] text-muted-foreground">Needs the repository to be indexed (see its chip under Repositories).</p>
          </div>
        </>
      )}
      <div className="flex justify-end gap-2">
        <Button type="button" variant="ghost" onClick={() => open.set(false)}>
          <X /> Close
        </Button>
        <Button type="submit" disabled={!to || p.busy}>
          {p.busy && <Loader2 className="animate-spin" />} Link
        </Button>
      </div>
    </form>
  );
}

// ---------------------------------------------------------------- connected

/** The memory sheet's Links section over live data: the add form's pickers (memories, tasks, symbols) and the link and unlink calls. */
export function MemoryLinksSection({
  potKey,
  memory,
  onMemory,
  onTask,
}: {
  potKey: string;
  memory: MemoryView;
  onMemory: (key: string) => void;
  onTask: (id: string) => void;
}) {
  const call = useProcCall();
  const busy = useStoreValue(false);
  const mq = useStoreValue("");
  const tq = useStoreValue("");
  const sq = useStoreValue("");
  const picked = useStoreValue<string | null>(null);
  const repos = useReposSource(potKey, "", { pageSize: 100 }).items.map((r) => r.name);
  const repo = picked.value ?? (repos.length === 1 ? repos[0]! : null);

  // memories: the pantry a page at a time, or ranked by a search (as the pantry itself)
  const mqRested = useDebounced(mq.value, QUERY_DEBOUNCE_MS).trim();
  const paged = useMemoriesSource(potKey, { enabled: !mqRested });
  const found = useProc("memoryRecall", { project: potKey, query: mqRested || null, limit: 50 }, { enabled: !!mqRested });
  const recalled = useMemo<ListSource<MemoryView>>(
    () => ({ items: found.data ?? [], hasNextPage: false, fetchNextPage: () => {}, isLoading: found.isLoading, isFetchingNextPage: false, error: found.error, pending: mq.value.trim() !== mqRested }),
    [found.data, found.isLoading, found.error, mq.value, mqRested],
  );
  const base = mqRested ? recalled : paged;
  const memories = useMemo<ListSource<MemoryView>>(() => ({ ...base, items: base.items.filter((x) => x.key !== memory.key) }), [base, memory.key]);
  const tasks = useTasksSource(potKey, { q: tq.value });
  const symbols = useSymbolsSource(potKey, repo, sq.value);

  async function add(rel: string, to: string, note: string | null) {
    busy.set(true);
    try {
      await call("memoryLink", { project: potKey, key: memory.key, to, rel, note });
      toast.success("Linked", { description: `${memory.key} ${relOf(rel)?.out.toLowerCase() ?? rel} ${to.replace(/^\w+:/, "")}` });
    } catch (e) {
      toast.error("Could not link", { description: errorMessage(e) });
    } finally {
      busy.set(false);
    }
  }
  async function unlink(l: MemoryLinkView) {
    // a link pointing at this memory is removed from the memory it starts at
    const incoming = l.direction === "in";
    try {
      await call("memoryUnlink", { project: potKey, key: incoming ? (l.memory ?? l.to.replace(/^memory:/, "")) : memory.key, to: incoming ? `memory:${memory.key}` : l.to, rel: l.rel });
      toast.success("Link removed");
    } catch (e) {
      toast.error("Could not remove the link", { description: errorMessage(e) });
    }
  }

  return (
    <MemoryLinks
      memory={memory}
      onMemory={onMemory}
      onTask={onTask}
      onUnlink={(l) => void unlink(l)}
      adder={
        <AddLinkForm
          memories={memories}
          onMemoryQuery={mq.set}
          tasks={tasks}
          onTaskQuery={tq.set}
          symbols={symbols}
          onSymbolQuery={sq.set}
          repos={repos}
          repo={repo}
          onRepo={picked.set}
          busy={busy.value}
          onAdd={(rel, to, note) => void add(rel, to, note)}
        />
      }
    />
  );
}
