import { Link } from "react-router";
import { Flame, TriangleAlert } from "lucide-react";
import { cn } from "@/lib/utils";

/**
 * The fire that serves a station or a relay wake target. Bound: the fire's name (saffron and pulsing when it is lit),
 * linking to its page. Unbound: "unbound", a warning, because every non-dedicated fire of the owner is woken for it until one of
 * them runs it and binds it.
 */
export function FireChip({ fire, lit, station, className }: { fire?: string | null | undefined; lit?: boolean | undefined; station?: string | undefined; className?: string | undefined }) {
  if (!fire) {
    return (
      <span
        className={cn("inline-flex items-center gap-1 rounded-full border border-destructive/40 px-2 py-px text-[11px] font-medium text-destructive", className)}
        title={`Not bound to a fire: the fires of its cook's bound relay targets, else every non-dedicated fire of its owner, are woken for it, and the first one that runs it binds it.${station ? ` Pin it now: corntchap-cli station bind ${station}` : ""}`}
      >
        <TriangleAlert className="size-3 shrink-0" aria-hidden="true" />
        unbound
      </span>
    );
  }
  return (
    <Link
      to={`/fires/${fire}`}
      className={cn(
        "inline-flex items-center gap-1 rounded-full border px-2 py-px font-mono text-[11px] font-medium outline-none hover:underline focus-visible:underline",
        lit ? "border-corn/60 bg-corn/15 text-corn-text" : "border-border bg-muted/60 text-muted-foreground",
        className,
      )}
      title={lit === undefined ? `Bound to fire ${fire}: its wakes reach only that fire` : `Bound to fire ${fire} (${lit ? "lit" : "dark"}): its wakes reach only that fire`}
    >
      <Flame className="size-3 shrink-0" aria-hidden="true" />
      {fire}
      {lit === false && <span className="sr-only"> (dark)</span>}
    </Link>
  );
}
