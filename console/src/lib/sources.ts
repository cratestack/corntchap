import type { ProcArgs } from "./data";
import { useListQuery, type ListQueryOptions } from "./list-query";
import type { PagedProc } from "./paging";
import { QUERY_DEBOUNCE_MS } from "./list-query";
import { useDebounced } from "./use-debounced";

/** A procedure's filters: its arguments without the paging (`page`) and the search text (`q`, typed live through the hook). */
type F<N extends PagedProc> = Omit<ProcArgs<N>, "page" | "q">;
/** The usual filters of a searchable list: the live search text, and whether to ask at all. */
type Q = Pick<ListQueryOptions, "q" | "enabled" | "pageSize">;
type O = Pick<ListQueryOptions, "enabled" | "pageSize">;
type Opt = keyof ListQueryOptions;

/** The procedure's own filters out of a hook's `f` (the query options stay with `useListQuery`). */
const own = <T extends object>(f: T) => Object.fromEntries(Object.entries(f).filter(([k]) => !["q", "enabled", "pageSize", "getCursor"].includes(k))) as Omit<T, Opt>;

// One typed hook per `*Page` procedure: the picker's / list's ListSource, rows typed as the generated item.

export const useUsersSource = (f: F<"userPage"> & Q = {}) => useListQuery("userPage", own(f), f);
export const useTeamsSource = (q = "", opts: O = {}) => useListQuery("teamPage", {}, { q, ...opts });
export const useTeamMembersSource = (team: string, f: Omit<F<"teamMemberPage">, "team"> & Q = {}) =>
  useListQuery("teamMemberPage", { team, ...own(f) }, f);
export const useCooksSource = (f: F<"cookPage"> & Q = {}) => useListQuery("cookPage", own(f), f);
export const useFiresSource = (q = "", f: F<"firePage"> = {}, opts: O = {}) => useListQuery("firePage", f, { q, ...opts });
export const useWakeTargetsSource = (cook: string, opts: O = {}) => useListQuery("wakeTargetPage", { cook }, opts);
export const useForgeUnfollowedSource = (q = "") => useListQuery("forgeUnfollowedPage", {}, { q });
export const useStationsSource = (f: F<"stationPage"> & Q = {}) =>
  useListQuery("stationPage", own(f), f);
export const useActivitySource = (project: string, f: Omit<F<"activityPage">, "project"> & O = {}) =>
  useListQuery("activityPage", { project, ...own(f) }, f);
export const useEventsSource = (project: string, f: Omit<F<"eventPage">, "project"> & O = {}) =>
  useListQuery("eventPage", { project, ...own(f) }, f);
export const useFilesSource = (project: string, f: Omit<F<"filePage">, "project"> & Q = {}) =>
  useListQuery("filePage", { project, ...own(f) }, f);
export const useUsageCooksSource = (f: F<"usageCookPage"> & Q = {}) => useListQuery("usageCookPage", own(f), f);
export const usePotsSource = (f: F<"potPage"> & Q = {}) => useListQuery("potPage", own(f), f);
export const useTasksSource = (project: string, f: Omit<F<"taskPage">, "project"> & Q = {}) =>
  useListQuery("taskPage", { project, ...own(f) }, f);
export const useQuestionsSource = (project: string, f: Omit<F<"questionPage">, "project"> & Q = {}) =>
  useListQuery("questionPage", { project, ...own(f) }, f);
export const useMenusSource = (project: string, f: Omit<F<"menuPage">, "project"> & Q = {}) => useListQuery("menuPage", { project, ...own(f) }, f);
export const useSavedViewsSource = (project: string, q = "", opts: O = {}) => useListQuery("savedViewPage", { project }, { q, ...opts });
export const useLabelsSource = (project: string, f: { q?: string; bucket?: string | null; enabled?: boolean } = {}) =>
  useListQuery("labelPage", { project, ...own(f) }, f);
export const useTagsSource = (project: string, f: { q?: string; kind?: string | null; enabled?: boolean } = {}) =>
  useListQuery("tagPage", { project, ...own(f) }, f);
export const useReposSource = (project: string, q = "", opts: O = {}) => useListQuery("repoPage", { project }, { q, ...opts });
export const useCommentsSource = (task: string, opts: O = {}) => useListQuery("commentPage", { task }, opts);
export const useMyQuestionsSource = (f: F<"questionMinePage"> & O = {}) => useListQuery("questionMinePage", own(f), f);
export const useReviewsSource = (project: string, f: Omit<F<"reviewPage">, "project"> & O = {}) =>
  useListQuery("reviewPage", { project, ...own(f) }, f);
export const useMyWorkQuestionsSource = (f: F<"myWorkQuestionPage"> & O = {}) => useListQuery("myWorkQuestionPage", own(f), { refreshLoaded: true, ...f });
export const useMyWorkReviewsSource = (f: F<"myWorkReviewPage"> & O = {}) => useListQuery("myWorkReviewPage", own(f), { refreshLoaded: true, ...f });
export const useMyWorkCommentsSource = (f: F<"myWorkCommentPage"> & O = {}) => useListQuery("myWorkCommentPage", own(f), { refreshLoaded: true, ...f });
export const useMemoriesSource = (project: string, f: Omit<F<"memoryPage">, "project"> & O = {}) => useListQuery("memoryPage", { project, ...own(f) }, f);

/** A repository's code-graph index state, a page of repositories (the pot's repos with their index). */
export const useRepoIndexSource = (project: string, opts: O = {}) => useListQuery("repoIndexPage", { project }, opts);
/**
 * Symbols of one repository's code graph whose name matches `name` (exact, then prefix, then similar), paged. `name` is
 * the search text typed live; it is sent once it has rested, and only from two characters (and with a repository).
 */
export const useSymbolsSource = (project: string, repo: string | null, name: string, f: Omit<F<"symbolFind">, "project" | "repo" | "name"> & O = {}) => {
  const rested = useDebounced(name, QUERY_DEBOUNCE_MS).trim();
  return useListQuery("symbolFind", { project, repo, name: rested, ...own(f) }, { ...f, enabled: (f.enabled ?? true) && !!repo && rested.length >= 2 });
};
