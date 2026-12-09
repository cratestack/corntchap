import { Loader2, RefreshCw } from "lucide-react";
import { toast } from "sonner";
import type { RepoIndexView } from "@corntchap/api";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { errorMessage } from "@/lib/api";
import { useProcCall } from "@/lib/data";
import { fmtAgo, plural, useNow } from "@/lib/format";
import { useIsPhone } from "@/lib/media";
import { useStoreValue } from "@/lib/use-store-value";
import { cn } from "@/lib/utils";

/** What the chip shows for one repository's code graph. */
export type IndexTone = "queued" | "indexing" | "ready" | "novec" | "failed" | "denied";

/** The chip's state: a ready index whose chunks have no vectors (the embedding endpoint was down or unset) is its own state. */
export function indexTone(i: RepoIndexView): IndexTone {
  if (i.state === "no_access") return "denied";
  if (i.state === "failed") return "failed";
  if (i.state === "indexing") return "indexing";
  if (i.state === "ready") return i.chunks > 0 && i.embedded === 0 ? "novec" : "ready";
  return "queued";
}

const REASONS: Record<string, string> = {
  no_access: "no access",
  unsupported_host: "unsupported host",
  too_large: "too large",
  too_many_files: "too many files",
  fetch: "fetch failed",
  parse_timeout: "parse timed out",
  gave_up: "gave up",
  db: "database error",
};
const REASON_WHY: Record<string, string> = {
  no_access: "The restaurant cannot read this repository: connect GitHub for its owner, or grant the app access.",
  unsupported_host: "Only GitHub repositories are indexed for now.",
  too_large: "The archive is over the size limit.",
  too_many_files: "The repository has more files than the limit.",
  fetch: "The commit or its archive could not be fetched (GitHub unreachable, rate limited, or a broken download). It is retried with a growing wait, then on the next push.",
  parse_timeout: "Reading the code took longer than the time limit.",
  gave_up: "Indexing failed too many times in a row. It is tried again on the next push, a manual reindex, or once a day.",
  db: "The result could not be saved. It is retried.",
};
const reasonText = (i: RepoIndexView) => (i.error_reason ? (REASONS[i.error_reason] ?? i.error_reason) : "error");

const DOT: Record<IndexTone, string> = {
  queued: "bg-muted-foreground/50",
  indexing: "bg-corn animate-pulse motion-reduce:animate-none",
  ready: "bg-success",
  novec: "bg-corn",
  failed: "bg-destructive",
  denied: "bg-muted-foreground/50",
};

const short = (sha?: string | null) => (sha ? sha.slice(0, 7) : null);

/** The chip's words: `ready · 3f9c2a1 · 2h`, `indexing 120/340`, `queued`, `failed: no access`, `ready · no vectors`. */
export function indexText(i: RepoIndexView, now: number): string {
  switch (indexTone(i)) {
    case "queued":
      return "queued";
    case "denied":
      return "another team's graph";
    case "indexing":
      return i.chunks > 0 ? `indexing ${i.embedded}/${i.chunks}` : "indexing";
    case "failed":
      return `failed: ${reasonText(i)}`;
    case "novec":
    case "ready": {
      const age = i.indexed_at ? fmtAgo(i.indexed_at, now).replace(" ago", "") : null;
      return ["ready", short(i.sha), age, indexTone(i) === "novec" ? "no vectors" : null].filter(Boolean).join(" · ");
    }
  }
}

/** One repository's index state as a small chip; a button when `onOpen` is given (opens the details). */
export function RepoIndexChip({ index, onOpen, className }: { index: RepoIndexView; onOpen?: (() => void) | undefined; className?: string }) {
  const now = useNow();
  const tone = indexTone(index);
  const cls = cn(
    "inline-flex max-w-full items-center gap-1.5 rounded-full border border-border bg-muted/60 px-2 py-0.5 font-mono text-[11px] font-medium",
    tone === "failed" && "border-destructive/40 bg-destructive/10 text-destructive",
    onOpen && "transition-colors hover:bg-muted focus-visible:ring-[3px] focus-visible:ring-ring/50 focus-visible:outline-none pointer-coarse:min-h-9 pointer-coarse:px-3",
    className,
  );
  const body = (
    <>
      <span aria-hidden="true" className={cn("size-2 shrink-0 rounded-full", DOT[tone])} />
      <span className="min-w-0 truncate">{indexText(index, now)}</span>
    </>
  );
  return onOpen ? (
    <button type="button" data-testid="index-chip" data-tone={tone} onClick={onOpen} aria-label={`Code index of ${index.repo}: ${indexText(index, now)}`} className={cls}>
      {body}
    </button>
  ) : (
    <span data-testid="index-chip" data-tone={tone} className={cls}>
      {body}
    </span>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="rounded-lg border border-border bg-muted/30 px-3 py-2">
      <dt className="text-[11px] text-muted-foreground">{label}</dt>
      <dd className="font-mono text-[15px] font-bold">{value}</dd>
    </div>
  );
}

/** The sheet's content: the stats, why it failed, what is waiting, and Reindex for managers. */
export function RepoIndexDetails({ index: i, canManage, busy, onReindex }: { index: RepoIndexView; canManage: boolean; busy: boolean; onReindex: () => void }) {
  const now = useNow();
  const tone = indexTone(i);
  const langs = i.languages.slice(0, 6);
  return (
    <div className="space-y-4 px-4 pb-2 sm:px-0">
      <p className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[13px]">
        <RepoIndexChip index={i} />
        {i.branch && <span className="font-mono text-[12px] text-muted-foreground">{i.branch}</span>}
        {i.indexed_at && <span className="text-muted-foreground">indexed {fmtAgo(i.indexed_at, now)}</span>}
      </p>
      {tone === "failed" && (
        <div role="alert" className="rounded-lg border border-destructive/40 bg-destructive/10 p-3 text-[13px]">
          <p className="font-medium">{reasonText(i)}</p>
          {i.error_reason && REASON_WHY[i.error_reason] && <p className="mt-1 text-muted-foreground">{REASON_WHY[i.error_reason]}</p>}
          {i.error && <p className="mt-1 break-words font-mono text-[12px] text-muted-foreground">{i.error}</p>}
        </div>
      )}
      {tone === "denied" && (
        <p role="note" className="rounded-lg border border-border bg-muted/40 p-3 text-[13px]">
          This private repository was added first by another team, so its code graph belongs to that team: this pot cannot search or read it. A super-admin can share it with this pot&apos;s team (<span className="font-mono">share_repo_index</span>).
        </p>
      )}
      {tone === "novec" && (
        <p className="rounded-lg border border-corn/50 bg-corn/10 p-3 text-[13px]">
          Search works by words and names only: no chunk has a vector yet (no embedding endpoint, or it was down). Reindex once it is back.
        </p>
      )}
      {(tone === "queued" || tone === "indexing") && (
        <p className="text-[13px] text-muted-foreground">
          {tone === "queued" ? "Waiting for the worker" : "Reading the code"}
          {i.queued_sha ? ` (commit ${short(i.queued_sha)})` : ""}. Code search for this repository answers when it is done.
        </p>
      )}
      {i.state !== "queued" && tone !== "denied" && (
        <dl className="grid grid-cols-2 gap-2 sm:grid-cols-4">
          <Stat label="Files" value={i.files.toLocaleString()} />
          <Stat label="Symbols" value={i.symbols.toLocaleString()} />
          <Stat label="Chunks" value={i.chunks.toLocaleString()} />
          <Stat label="Vectors" value={`${i.embedded.toLocaleString()}/${i.chunks.toLocaleString()}`} />
        </dl>
      )}
      {i.sha && (
        <p className="text-[12.5px] text-muted-foreground">
          Commit <span className="font-mono">{short(i.sha)}</span>
          {langs.length > 0 && <> · {langs.map((l) => `${l.language} ${l.files}`).join(", ")}</>}
        </p>
      )}
      {i.shared_pots > 1 && <p className="text-[12.5px] text-muted-foreground">The graph is shared with {plural(i.shared_pots - 1, "other pot")}.</p>}
      {canManage && tone !== "denied" && (
        <Button onClick={onReindex} disabled={busy || tone === "queued" || tone === "indexing"} className="pointer-coarse:h-11 max-sm:w-full">
          {busy ? <Loader2 className="animate-spin" /> : <RefreshCw />} Reindex
        </Button>
      )}
    </div>
  );
}

/** A repository's index details: a bottom sheet on phones, a dialog from `md`. */
export function RepoIndexSheet({
  index,
  canManage,
  busy = false,
  onReindex,
  onClose,
}: {
  index: RepoIndexView | null;
  canManage: boolean;
  busy?: boolean;
  onReindex: () => void;
  onClose: () => void;
}) {
  const phone = useIsPhone();
  const title = index ? `Code index of ${index.repo}` : "Code index";
  const desc = "What is indexed of this repository, and when";
  const body = index && <RepoIndexDetails index={index} canManage={canManage} busy={busy} onReindex={onReindex} />;
  return phone ? (
    <Sheet open={!!index} onOpenChange={(o) => !o && onClose()}>
      <SheetContent side="bottom" className="gap-3 overflow-y-auto">
        <SheetHeader className="pt-0 text-left">
          <SheetTitle>{title}</SheetTitle>
          <SheetDescription>{desc}</SheetDescription>
        </SheetHeader>
        {body}
      </SheetContent>
    </Sheet>
  ) : (
    <Dialog open={!!index} onOpenChange={(o) => !o && onClose()}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader className="text-left">
          <DialogTitle>{title}</DialogTitle>
          <DialogDescription>{desc}</DialogDescription>
        </DialogHeader>
        {body}
      </DialogContent>
    </Dialog>
  );
}

/** The repository whose chip was tapped (by name) and its Reindex call: for a list of repository rows. */
export function useRepoIndexSheet(project: string) {
  const call = useProcCall();
  const open = useStoreValue<string | null>(null);
  const busy = useStoreValue(false);
  async function reindex(repo: string) {
    busy.set(true);
    try {
      await call("repoReindex", { project, repo, full: null });
      toast.success(`${repo} queued for a new index`);
    } catch (e) {
      toast.error("Could not reindex", { description: errorMessage(e) });
    } finally {
      busy.set(false);
    }
  }
  return { open: open.value, setOpen: open.set, busy: busy.value, reindex };
}
