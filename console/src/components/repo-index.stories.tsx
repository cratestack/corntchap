import type { Meta, StoryObj } from "@storybook/react-vite";
import type { RepoIndexView } from "@corntchap/api";
import { RepoIndexChip, RepoIndexDetails, RepoIndexSheet } from "./repo-index";

const AGO = (h: number) => new Date(Date.now() - h * 3_600_000).toISOString();
const base: RepoIndexView = {
  repo: "backend",
  url: "https://github.com/acme/backend.git",
  branch: "main",
  state: "ready",
  sha: "3f9c2a1b7e0d44c1a9b8e7d6c5b4a3928170f6e5",
  indexed_at: AGO(2),
  files: 1240,
  symbols: 9312,
  chunks: 5120,
  embedded: 5120,
  languages: [
    { language: "rust", files: 812 },
    { language: "markdown", files: 96 },
    { language: "typescript", files: 210 },
  ],
  shared_pots: 1,
};
export const STATES: Record<string, RepoIndexView> = {
  queued: { ...base, state: "queued", sha: null, indexed_at: null, files: 0, symbols: 0, chunks: 0, embedded: 0, languages: [], queued_sha: "9ab01c2d3e4f" },
  indexing: { ...base, state: "indexing", embedded: 1800, queued_sha: "9ab01c2d3e4f" },
  indexingStarting: { ...base, state: "indexing", chunks: 0, embedded: 0, files: 0, symbols: 0, languages: [] },
  ready: base,
  readyShared: { ...base, shared_pots: 3, indexed_at: AGO(80) },
  noVectors: { ...base, embedded: 0 },
  failedNoAccess: { ...base, state: "failed", error_reason: "no_access", error: "404 Not Found from codeload.github.com/acme/backend/tar.gz/main", sha: null, indexed_at: null, files: 0, symbols: 0, chunks: 0, embedded: 0, languages: [] },
  anotherTeam: { ...base, state: "no_access", sha: null, indexed_at: null, branch: null, files: 0, symbols: 0, chunks: 0, embedded: 0, languages: [], error_reason: "no_access", error: "this repository's graph belongs to another team" },
  failedGaveUp: { ...base, state: "failed", error_reason: "gave_up", error: "gave up after 8 attempts; the last failure was fetch: GitHub answered 502" },
  failedTooLarge: { ...base, state: "failed", error_reason: "too_large", error: "archive is 612 MB, the limit is 512 MB" },
};

const meta = {
  title: "Console/RepoIndex",
  decorators: [(Story) => <div className="min-h-dvh bg-background p-4 md:p-8"><div className="mx-auto max-w-xl"><Story /></div></div>],
} satisfies Meta;
export default meta;
type Story = StoryObj<typeof meta>;

/** Every state of the chip, as the repository rows show them. */
export const Chips: Story = {
  render: () => (
    <ul className="space-y-3">
      {Object.entries(STATES).map(([k, i]) => (
        <li key={k} className="flex min-w-0 items-center gap-3">
          <span className="w-24 shrink-0 font-mono text-[11px] text-muted-foreground">{k}</span>
          <RepoIndexChip index={i} onOpen={() => {}} />
        </li>
      ))}
    </ul>
  ),
};

export const Queued: Story = { render: () => <RepoIndexChip index={STATES.queued!} /> };
export const Indexing: Story = { render: () => <RepoIndexChip index={STATES.indexing!} /> };
export const Ready: Story = { render: () => <RepoIndexChip index={STATES.ready!} /> };
export const NoVectors: Story = { render: () => <RepoIndexChip index={STATES.noVectors!} /> };
export const Failed: Story = { render: () => <RepoIndexChip index={STATES.failedNoAccess!} /> };

/** The details a tap opens, for a manager: stats, and Reindex. */
export const DetailsReady: Story = { render: () => <RepoIndexDetails index={STATES.readyShared!} canManage busy={false} onReindex={() => {}} /> };
export const DetailsFailed: Story = { render: () => <RepoIndexDetails index={STATES.failedNoAccess!} canManage busy={false} onReindex={() => {}} /> };
export const DetailsNoVectors: Story = { render: () => <RepoIndexDetails index={STATES.noVectors!} canManage busy onReindex={() => {}} /> };
export const DetailsIndexingReader: Story = { render: () => <RepoIndexDetails index={STATES.indexing!} canManage={false} busy={false} onReindex={() => {}} /> };

/** The sheet itself: a bottom sheet on phones, a dialog from `md`. */
export const Sheet: Story = { render: () => <RepoIndexSheet index={STATES.failedTooLarge!} canManage onReindex={() => {}} onClose={() => {}} /> };
