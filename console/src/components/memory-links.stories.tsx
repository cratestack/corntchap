import type { Meta, StoryObj } from "@storybook/react-vite";
import type { MemoryLinkView, MemoryView, SymbolView, TaskView } from "@corntchap/api";
import { staticSource } from "@/lib/listbox";
import { AddLinkForm, MemoryLinks } from "./memory-links";

const at = new Date(Date.now() - 86_400_000).toISOString();
const link = (id: string, rel: string, target_kind: string, to: string, extra: Partial<MemoryLinkView> = {}): MemoryLinkView => ({
  id, rel, direction: "out", target_kind, to, origin: "agent", created_by: "rita", created_at: at, stale: false, ...extra,
});

const links: MemoryLinkView[] = [
  link("1", "relates_to", "memory", "memory:deploy-notes", { memory: "deploy-notes", title: "Deploy notes for the blue/green switch" }),
  link("2", "relates_to", "task", "task:PAY-12", { task: "PAY-12" }),
  link("3", "about", "repo", "repo:backend", { repo: "backend" }),
  link("4", "about", "file", "file:backend:src/refunds/retry.rs", { repo: "backend", path: "src/refunds/retry.rs" }),
  link("5", "about", "symbol", "symbol:backend:src/refunds/retry.rs::RetryPolicy::next_delay", { repo: "backend", symbol: "src/refunds/retry.rs::RetryPolicy::next_delay", note: "the cap lives here" }),
  link("6", "about", "symbol", "symbol:backend:src/old/gone.rs::vanished", { repo: "backend", symbol: "src/old/gone.rs::vanished", stale: true }),
  link("7", "supersedes", "memory", "memory:retry-v1", { memory: "retry-v1", title: "Retries: fixed delay" }),
  link("8", "derived_from", "task", "task:PAY-3", { task: "PAY-3", origin: "auto" }),
];
const from: MemoryLinkView[] = [
  link("9", "relates_to", "memory", "memory:webhook-signing", { direction: "in", memory: "webhook-signing", title: "Webhook signing secrets rotate monthly" }),
  link("10", "contradicts", "memory", "memory:retry-folklore", { direction: "in", memory: "retry-folklore", title: "Retries are never needed" }),
];
const m = (extra: Partial<MemoryView> = {}): Pick<MemoryView, "key" | "links" | "linked_from" | "superseded_by" | "contradicts"> => ({
  key: "refund-retries", links, linked_from: from, superseded_by: null, contradicts: [], ...extra,
});

const meta = {
  title: "Console/MemoryLinks",
  decorators: [(Story) => <div className="min-h-dvh bg-background p-4 md:p-8"><div className="mx-auto max-w-lg"><Story /></div></div>],
} satisfies Meta;
export default meta;
type Story = StoryObj<typeof meta>;

const noop = () => {};
const memories = staticSource<MemoryView>([
  { key: "deploy-notes", title: "Deploy notes", kind: "howto" } as MemoryView,
  { key: "retry-v1", title: "Retries: fixed delay", kind: "decision" } as MemoryView,
]);
const tasks = staticSource<TaskView>([{ id: "PAY-12", title: "Retry the refund webhook" } as TaskView, { id: "PAY-13", title: "Ledger export" } as TaskView]);
const symbols = staticSource<SymbolView>([
  { id: "src/refunds/retry.rs::RetryPolicy::next_delay", kind: "method", name: "next_delay", path: "src/refunds/retry.rs", fan_in: 4, fan_out: 1 },
  { id: "src/refunds/retry.rs::RetryPolicy", kind: "struct", name: "RetryPolicy", path: "src/refunds/retry.rs", fan_in: 9, fan_out: 0 },
]);
const form = (defaultOpen: boolean, repos = ["backend"]) => (
  <AddLinkForm memories={memories} onMemoryQuery={noop} tasks={tasks} onTaskQuery={noop} symbols={symbols} onSymbolQuery={noop} repos={repos} repo={repos[0] ?? null} onRepo={noop} onAdd={noop} defaultOpen={defaultOpen} />
);

/** Out and in, grouped by relation; targets as memory, task, repository, file and symbol chips; a stale symbol is struck through. */
export const Full: Story = { render: () => <MemoryLinks memory={m()} onUnlink={noop} onMemory={noop} onTask={noop} adder={form(false)} /> };
/** The memory was replaced by a newer one. */
export const Superseded: Story = { render: () => <MemoryLinks memory={m({ superseded_by: "refund-retries-v2", links: [], linked_from: [] })} onMemory={noop} /> };
/** Two memories disagree. */
export const Contradicts: Story = { render: () => <MemoryLinks memory={m({ contradicts: ["retry-folklore", "retry-old"] })} onUnlink={noop} onMemory={noop} onTask={noop} /> };
/** A reader cannot remove links: no remove buttons. */
export const ReadOnly: Story = { render: () => <MemoryLinks memory={m()} onMemory={noop} onTask={noop} /> };
export const Empty: Story = { render: () => <MemoryLinks memory={m({ links: [], linked_from: [] })} adder={form(false)} /> };
/** The add form open (Memory target; switch to Task or Code in the form). */
export const AddForm: Story = { render: () => <MemoryLinks memory={m({ links: links.slice(0, 2), linked_from: [] })} onUnlink={noop} adder={form(true)} /> };
export const AddFormManyRepos: Story = { render: () => form(true, ["backend", "web", "infra"]) };
