import { create } from "zustand";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import type {
  BranchInfo,
  Brief,
  CiJob,
  CommitInfo,
  CommitSuggestion,
  ConflictContents,
  ConflictState,
  FileDiff,
  FileStatus,
  ForgeStatus,
  GitIdentity,
  GraphEdge,
  HunkLineSelection,
  LfsInfo,
  Pipeline,
  PipelineStatus,
  PrInfo,
  RebaseProgress,
  StashInfo,
  Story,
  TagInfo,
  UndoAction,
  WipBriefs,
  WorktreeInfo,
  IntentMark,
} from "@/types/git";
import type { GraphColumnVisibility } from "@/components/graph/commit-graph-canvas";
import type { GraphDensity } from "@/lib/graph-density";
import type { DateFormatId } from "@/lib/date-format";

export interface SidebarSections {
  branches: boolean;
  ci: boolean;
  stashes: boolean;
  tags: boolean;
  worktrees: boolean;
}

const DEFAULT_SIDEBAR_SECTIONS: SidebarSections = {
  branches: true,
  ci: false,
  stashes: true,
  tags: true,
  worktrees: true,
};

import {
  openRepo,
  getCommits,
  getBranches,
  getRefMru,
  checkoutBranch,
  createBranchCmd,
  fetchRepo,
  pullRepo,
  pushRepo,
  forcePushRepo,
  getFileStatus,
  getFileDiff,
  discardFiles as discardFilesCmd,
  discardAllChanges as discardAllCmd,
  stageFiles as stageFilesCmd,
  unstageFiles as unstageFilesCmd,
  createCommit,
  rewordCommit as rewordCommitCmd,
  getCommitFiles,
  getCommitFileDiff,
  getWipBriefs,
  getCommitBrief,
  attachCommitBrief,
  getBriefMarks,
  generateBrief as generateBriefCmd,
  getCommitStory,
  getWorktreeStory,
  syncBriefs,
  getStashes,
  stashPush as stashPushCmd,
  stashPop as stashPopCmd,
  stashDrop as stashDropCmd,
  stashApply as stashApplyCmd,
  getStashFiles,
  getStashFileDiff,
  getTags,
  createTagCmd,
  deleteTagCmd,
  pushTagCmd,
  getUndoAction,
  undoLast,
  resolveConflictOurs as resolveOursCmd,
  resolveConflictTheirs as resolveTheirsCmd,
  resetToCommit as resetToCommitCmd,
  cherryPickCommit,
  rebaseOnto as rebaseOntoCmd,
  mergeBranch as mergeBranchCmd,
  getMergeMessage as getMergeMessageCmd,
  deleteBranch as deleteBranchCmd,
  getConflictState,
  abortOperation as abortOperationCmd,
  continueOperation as continueOperationCmd,
  getRebaseProgress as getRebaseProgressCmd,
  lfsCheckInitialized,
  aiAvailable,
  lfsGetInfo,
  lfsInitialize,
  lfsTrackPattern as lfsTrackCmd,
  lfsUntrackPattern as lfsUntrackCmd,
  lfsPruneObjects as lfsPruneCmd,
  getGitIdentity as getGitIdentityCmd,
  getForgeStatus,
  saveForgeToken as saveForgeTokenCmd,
  deleteForgeToken as deleteForgeTokenCmd,
  getPrForBranch as getPrForBranchCmd,
  clearPrCache as clearPrCacheCmd,
  openUrl as openUrlCmd,
  getPipelinesForBranch,
  getPipelineJobs,
  getCiJobLog,
  stagePatch as stagePatchCmd,
  unstagePatch as unstagePatchCmd,
  getConflictContents as getConflictContentsCmd,
  resolveConflictManual as resolveConflictManualCmd,
  revertCommit as revertCommitCmd,
  checkoutDetached as checkoutDetachedCmd,
  createBranchAt as createBranchAtCmd,
  renameBranchCmd,
  renameBranchOnRemote,
  deleteRemoteBranch as deleteRemoteBranchCmd,
  setUpstream as setUpstreamCmd,
  stashPushFiles as stashPushFilesCmd,
  showInFolder as showInFolderCmd,
  openInDefaultEditor as openInEditorCmd,
  deleteFileCmd,
  getWorktrees,
  suggestWorktreePath,
  addWorktreeCmd,
  removeWorktreeCmd,
  pruneWorktreesCmd,
  showWorktreeInFolder,
} from "@/lib/commands";
import { errorMessage, showError, showSuccess } from "@/lib/toast";
import { generatePatch, generateHunkPatch } from "@/lib/patch";
import { computeDiffRegions, buildOutputWithSources, isEditableRegion } from "@/lib/conflict-regions";
import { isHeavyConflict } from "@/lib/diff-size";
import { MultiStepAction } from "@/lib/multi-step";
import { flattenJobs } from "@/lib/ci-utils";
import {
  addRecentRepo,
  getRecentRepos,
  removeRecentRepo,
  updateRepoForgeInfo,
  getUiState,
  setUiState,
  type RecentRepo,
} from "@/lib/database";

/** Files with more than this many changed lines show a "Load anyway" guard */
const LARGE_DIFF_THRESHOLD = 10_000;

/** Parse a Tauri error to detect hook failures.
 *  Hook errors are serialized as `[hook:<name>] <output>` by the Rust backend. */
function parseError(e: unknown): { hookName: string | null; message: string } {
  const msg = errorMessage(e);
  const match = msg.match(/^\[hook:([\w-]+)\]\s*(.*)/s);
  return match
    ? { hookName: match[1], message: match[2] || "Hook failed" }
    : { hookName: null, message: msg };
}

/** Check if a file exceeds the large diff threshold. */
function isLargeDiff(files: FileStatus[], path: string): number | false {
  const file = files.find((f) => f.path === path);
  const total = (file?.additions ?? 0) + (file?.deletions ?? 0);
  return total > LARGE_DIFF_THRESHOLD ? total : false;
}

/**
 * Builds a content signature for a diff so we can skip re-renders when polling
 * returns identical content. Includes line origin + content so we catch
 * in-place edits that don't change line counts (e.g. a one-character typo fix).
 *
 * The signature is cached by reference to the diff object — a 10k-line diff
 * serializes to a multi-MB string, and the polled-but-unchanged case (the
 * common one) would otherwise pay that cost twice every 5 seconds.
 */
const diffSignatureCache = new WeakMap<FileDiff, string>();
function diffSignature(diff: FileDiff): string {
  const cached = diffSignatureCache.get(diff);
  if (cached !== undefined) return cached;
  const sig = diff.hunks
    .map((h) => `${h.header}\n${h.lines.map((l) => l.origin + l.content).join("\n")}`)
    .join("\n");
  diffSignatureCache.set(diff, sig);
  return sig;
}

// Module-level in-flight guard for refreshActiveDiff. Without it, a slow
// `getFileDiff` IPC under a 5-second poll cadence could let multiple fetches
// stack up; we skip new attempts while one is already running.
let refreshDiffInFlight = false;

/** Auto-select the first conflicted file so the user lands in the conflict editor immediately. */
function autoSelectFirstConflict(
  statuses: FileStatus[],
  get: () => RepoState,
): void {
  const first = statuses.find((f) => f.is_conflicted);
  if (first && !get().selectedFilePath) {
    get().selectFile(first.path, false);
  }
}

/** Batch-analyze conflicted files to find which ones are fully auto-resolved. */
async function analyzeConflictFiles(
  files: FileStatus[],
  set: (state: Partial<RepoState>) => void,
): Promise<void> {
  const conflicted = files.filter((f) => f.is_conflicted);
  if (conflicted.length === 0) {
    set({ conflictAutoResolvedFiles: new Map() });
    return;
  }
  const results = await Promise.all(
    conflicted.map(async (f): Promise<[string, string] | null> => {
      try {
        const contents = await getConflictContentsCmd(f.path);
        // Same guard the editor uses: diffing a 4 MB file here would hang the
        // app on rebase entry, before the user has clicked anything.
        if (isHeavyConflict(contents)) return null;
        const regions = computeDiffRegions(contents.ours, contents.theirs, contents.base ?? undefined);
        const hasRealConflict = regions.some(isEditableRegion);
        const hasAutoResolved = regions.some((r) => r.type === "auto-resolved");
        if (!hasRealConflict && hasAutoResolved) {
          const { text } = buildOutputWithSources(regions, new Map());
          return [f.path, text];
        }
        return null;
      } catch {
        return null;
      }
    }),
  );
  const map = new Map<string, string>();
  for (const entry of results) {
    if (entry) map.set(entry[0], entry[1]);
  }
  set({ conflictAutoResolvedFiles: map });
}

/**
 * Refuse an action that would move HEAD, rewrite the index, or touch the
 * working tree while a rebase / merge / cherry-pick / revert sits paused.
 *
 * Git permits most of these mid-operation and they corrupt it silently: a
 * `stash` after staging a resolution drops the commit and `--continue` still
 * reports success; `checkout -b` leaves a stray branch at the rebase output.
 * Guarding here rather than in the components covers every entry point —
 * titlebar, graph context menus, branch list, keyboard — including ones added
 * later. Conflict resolution itself (stage / unstage / discard / commit /
 * continue / abort) is deliberately not guarded, and neither are read-only or
 * ref-only actions like fetch.
 */
/** Exchange brief notes with origin after a network op; no-op unless the repo
 *  opted in, and never fails the op that triggered it. */
function syncBriefNotes(push: boolean) {
  syncBriefs(push).catch((e) => showError("Sync Change Briefs", e));
}

function blockedByOperation(get: () => RepoState, label: string): boolean {
  const conflict = get().conflictState;
  if (!conflict?.in_progress) return false;
  toast.error(`Can't ${label} — ${conflict.operation} in progress`, {
    description: "Resolve the conflicts and continue, or abort the operation first.",
  });
  return true;
}

/**
 * Handle a git operation that may result in conflicts (cherry-pick, rebase, merge, revert).
 * On error, checks for conflict state and refreshes the UI accordingly.
 */
async function handleConflictError(
  e: unknown,
  operationLabel: string,
  set: (state: Partial<RepoState>) => void,
  get: () => RepoState,
  extra?: () => Promise<void>,
): Promise<void> {
  set({ isLoading: false });
  const conflict = await getConflictState().catch(() => null);
  if (conflict?.in_progress) {
    const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus().catch(() => [])]);
    set({ ...repoData, fileStatuses: statuses, conflictState: conflict });
    analyzeConflictFiles(statuses, set).catch(() => {});
    autoSelectFirstConflict(statuses, get);
    if (extra) await extra();
    toast.error(`${operationLabel} has conflicts — resolve them, then continue or abort`);
  } else {
    const { hookName, message } = parseError(e);
    if (hookName) {
      showError(`Hook '${hookName}' failed`, message);
    } else {
      showError(operationLabel, message);
    }
  }
}

/**
 * Apply the result of a merge-like operation (merge / rebase / cherry-pick /
 * revert / their continue) that succeeded without throwing.
 *
 * Reloads repo data, working-tree status, and conflict state together, writes
 * them to the store, and — when the operation left conflicts — analyzes
 * auto-resolved files and auto-selects the first conflicted file. Returns the
 * fresh conflict state so the caller can pick its own success/conflict messaging
 * and any operation-specific follow-up (rebase progress, MERGE_MSG prefill).
 *
 * This is the success-path twin of [handleConflictError]; both keep the
 * conflict-entry choreography in one place.
 */
async function reloadAfterMergeLike(
  set: (state: Partial<RepoState>) => void,
  get: () => RepoState,
  extra?: Partial<RepoState>,
) {
  const [repoData, statuses, conflict] = await Promise.all([
    fetchRepoData(),
    getFileStatus(),
    getConflictState(),
  ]);
  set({ ...repoData, isLoading: false, fileStatuses: statuses, conflictState: conflict, ...extra });
  if (conflict.in_progress) {
    analyzeConflictFiles(statuses, set).catch(() => {});
    autoSelectFirstConflict(statuses, get);
  }
  return conflict;
}

export interface StoryState {
  /** null: the working changes. */
  commitId: string | null;
  story: Story | null;
  /** Shown in the centre panel. False: loaded only for the Brief tab, which
   *  lists the steps under their intents. */
  open: boolean;
  loading: boolean;
  error: string | null;
  /** The part picked in the Brief tab, shown alone; null shows it all. */
  pick: StoryPick | null;
  /** Where to scroll once shown: a step (index into `story.steps`) or the
   *  leftovers, and a file in it; no step is the top. `seq` changes per
   *  request, so the same target can be asked for again. */
  focus: { step?: number | "leftovers"; path?: string; seq: number } | null;
}

/** A brief, an intent in it, a step of that intent (index into
 *  `story.steps`) or a file of that step, as picked in the Brief tab. Keys
 *  from `briefKey` / `intentKey`. */
export interface StoryPick {
  brief: string;
  intent?: string;
  step?: number;
  path?: string;
}

/** Where to open the story. */
export interface StoryAt {
  /** Show only this part. */
  pick?: StoryPick;
  /** Scroll to this file: in `pick.step` when given, else where it first shows. */
  path?: string;
  /** No story at hand, or (for `path`) none of this file in it: open the
   *  regular diff instead. */
  fallback?: () => void;
}

/** Bumped per story request, so a slow one that lost the race is dropped. */
let storySeq = 0;
let focusSeq = 0;

/** The story the briefs tell: a commit's, or the working changes' (`null`).
 *  Never calls Claude: whatever writes a brief writes its story. */
const readStory = (commitId: string | null) =>
  commitId === null ? getWorktreeStory() : getCommitStory(commitId);

/** Where `at` scrolls in `story`; undefined when its file is nowhere in it. */
function storyFocus(story: Story, at: StoryAt | undefined): StoryState["focus"] | undefined {
  if (at?.pick?.step !== undefined) return { step: at.pick.step, path: at.path, seq: ++focusSeq };
  if (at?.path) {
    const shows = (s: { pieces: Story["leftovers"] }) => s.pieces.some((p) => p.path === at.path);
    const i = story.steps.findIndex(shows);
    const step = i >= 0 ? i : shows({ pieces: story.leftovers }) ? "leftovers" : null;
    return step === null ? undefined : { step, path: at.path, seq: ++focusSeq };
  }
  return at?.pick ? { seq: ++focusSeq } : null;
}

/** Re-read the story loaded for `commitId` in place, keeping what is shown:
 *  the briefs were rewritten, or the tree moved. Drops it once there is none. */
// One re-read at a time: overlapping ones share a seq, so a slow older read
// could land last. A request during one runs again after it, with fresh data.
let rereading = false;
let rereadNext: string | null | undefined;
async function rereadStory(commitId: string | null, get: () => RepoState, set: (s: Partial<RepoState>) => void) {
  if (rereading) {
    rereadNext = commitId;
    return;
  }
  rereading = true;
  try {
    let next: string | null | undefined = commitId;
    while (next !== undefined) {
      rereadNext = undefined;
      await rereadOnce(next, get, set);
      next = rereadNext;
    }
  } finally {
    rereading = false;
  }
}

async function rereadOnce(commitId: string | null, get: () => RepoState, set: (s: Partial<RepoState>) => void) {
  const open = get().story;
  if (!open || open.commitId !== commitId || open.loading) return;
  const seq = storySeq;
  try {
    const story = await readStory(commitId);
    const now = get().story;
    if (seq !== storySeq || !now || now.commitId !== commitId) return;
    if (!story) {
      if (!now.story) return;
      storySeq++;
      set({ story: null });
    } else if (JSON.stringify(story) !== JSON.stringify(now.story)) set({ story: { ...now, story, error: null } });
  } catch {
    // Background check: the next poll or brief change tries again.
  }
}

/** Follow the tree with a loaded working-changes story. */
// ponytail: reads the whole diff on every poll while a worktree story is
// loaded (the Brief tab keeps one whenever a draft tells a story); compare
// file stats first if that gets slow on big trees.
function refreshWorktreeStory(get: () => RepoState, set: (s: Partial<RepoState>) => void) {
  if (get().story?.story) rereadStory(null, get, set);
}

interface RepoState {
  repoPath: string | null;
  repoName: string | null;
  commits: CommitInfo[];
  edges: GraphEdge[];
  totalLanes: number;
  headCommitId: string | null;
  branches: BranchInfo[];
  /** Ref name → unix timestamp of its tip commit. Drives MRU ordering for
   *  overlapping badges and the commit-graph edge draw order. */
  refMru: Map<string, number>;
  currentBranch: string | null;
  selectedCommitId: string | null;
  isLoading: boolean;
  error: string | null;

  /** Raw text in the filter input (immediate). Lifted into the store so the
   *  global Escape handler can clear it regardless of focus. */
  filterInput: string;
  /** Global filter query (debounced). Drives the sidebar lists, the commit
   *  graph dimming, and the right-column changed-files lists. */
  filterQuery: string;

  // Staging (working tree)
  fileStatuses: FileStatus[];
  selectedFilePath: string | null;
  selectedFileStaged: boolean;

  // Active diff — displayed in center panel
  activeDiff: FileDiff | null;
  /** True when a diff is being fetched */
  diffLoading: boolean;
  /** Set when a large diff is deferred — fetch only when user clicks "Load anyway" */
  largeDiffPending: {
    path: string;
    staged?: boolean;
    commitId?: string;
    stashIndex?: number;
    totalChanges: number;
    loading?: boolean;
  } | null;

  // Historical commit files
  commitFiles: FileStatus[];
  commitFilesLoading: boolean;

  /** Agent Change Brief drafts for the working tree (#84). */
  wipBriefs: WipBriefs;
  /** Change Brief note on the selected commit; null when none (or loading). */
  commitBrief: Brief[] | null;
  /** Right-column view when a brief exists. */
  detailTab: "brief" | "files";
  setDetailTab: (tab: "brief" | "files") => void;
  /** Infer a commit's brief with Claude, and write every brief's story again. */
  generateBrief: (commitId: string) => Promise<void>;
  /** The story loaded for `commitId` (null: no commit, the working changes);
   *  in the centre panel while `open` and `commitId` is the selected commit. */
  story: StoryState | null;
  /** Open the story the briefs of a commit, or of the working changes for
   *  `null`, tell. With `at`, show that part; no story at hand (or none of
   *  `at.path` in it) opens the regular diff instead. Without `at`, the whole
   *  story. Never calls Claude. */
  openStory: (commitId: string | null, at?: StoryAt) => Promise<void>;
  /** Load the story without showing it, for the Brief tab, or re-read it in
   *  place once loaded (the briefs changed). Never calls Claude. */
  peekStory: (commitId: string | null) => Promise<void>;
  /** Hide the story; a loaded one stays for the Brief tab. */
  closeStory: () => void;

  commitMessage: string;
  commitDescription: string;
  /** Files the last suggestion couldn't read; shown while its subject and the
   *  staged set it was written for stand. */
  unseenFiles:
    | (Pick<CommitSuggestion, "subject" | "binary" | "truncated"> & { staged: string })
    | null;

  /** When true, the next commit amends HEAD instead of creating a new one */
  amendMode: boolean;

  // Stash
  stashes: StashInfo[];
  selectedStashIndex: number | null;

  // Tags
  tags: TagInfo[];

  // Worktrees
  worktrees: WorktreeInfo[];

  /** Commits with a Change Brief note, to their intents' risk (graph heat). */
  briefMarks: Record<string, IntentMark[]>;

  // Force push
  forcePushPending: boolean;

  // Conflict state
  conflictState: ConflictState | null;
  conflictContents: ConflictContents | null;
  conflictOutputText: string | null;
  /** Auto-resolved conflict files: path → pre-computed output text for quick save */
  conflictAutoResolvedFiles: Map<string, string>;
  rebaseProgress: RebaseProgress | null;

  // Dirty working tree dialog — shown when an operation needs a clean tree
  dirtyActionPending: {
    operation: "pull" | "merge" | "cherry-pick" | "revert";
    targetName: string;
    changesCount: number;
  } | null;

  // Remote checkout dialog
  remoteCheckoutPending: {
    localName: string;
    remoteName: string;
    alreadyOnLocal: boolean;
  } | null;

  // Force confirmation — set when git refuses the safe delete/remove
  forcePending: { kind: "branch" | "worktree"; target: string } | null;

  // Undo
  undoInfo: UndoAction | null;
  /** Timestamp of last undo — suppresses undo refresh for a few seconds to prevent undo-of-undo loop */
  lastUndoTime: number;

  // Recent repos
  recentRepos: RecentRepo[];

  // LFS
  lfsInfo: LfsInfo | null;

  /** Claude Code CLI detected on this machine (machine-level, not per repo). */
  claudeAvailable: boolean;
  /** `claude --model` value for commit suggestions (alias or full id). */
  aiModel: string;
  /** Commit suggestions fill the description too; off means subject only. */
  suggestBody: boolean;

  // Git identity
  gitIdentity: GitIdentity | null;

  // Forge
  forgeStatus: ForgeStatus | null;
  /** branch name → PrInfo (or null = "checked, no open PR") */
  prCache: Record<string, PrInfo | null>;

  // CI / Pipelines
  ciPipelines: Pipeline[];
  /** Jobs per pipeline — keyed by pipeline ID, eagerly loaded. */
  ciJobsMap: Record<number, CiJob[]>;
  /** Hidden pipeline source names (e.g. "schedule"). Persisted in ui_state. */
  ciHiddenSources: Set<string>;
  ciSelectedPipelineId: number | null;
  ciSelectedJobId: number | null;
  ciJobLog: string | null;
  ciLoading: boolean;
  ciPolling: boolean;

  /** Global file view mode — persisted across all views */
  fileViewMode: "flat" | "tree";

  /** Diff view layout — unified (interleaved) or side-by-side (split columns) */
  diffViewMode: "unified" | "side-by-side";
  /** Image diff view mode — unified (single image), side-by-side, or swipe overlay */
  imageDiffViewMode: "unified" | "side-by-side" | "swipe";
  /** Whether long lines wrap in the diff viewer */
  diffWrapLines: boolean;
  /** Whether Unity YAML assets open in the object-level (semantic) diff */
  diffUnitySemantic: boolean;
  /** Whether unchanged context between hunks starts expanded */
  diffExpandContext: boolean;
  /** Whether the base (merge ancestor) section of conflict regions starts expanded */
  conflictShowBase: boolean;

  /** Which optional graph columns are visible (global) */
  graphColumnVisibility: GraphColumnVisibility;
  /** Date format used in the graph date column (global) */
  graphDateFormat: DateFormatId;
  /** Graph spacing tier — row pitch / node size / badge height (global) */
  graphDensity: GraphDensity;
  /** Render graph commit nodes as dots (no avatars) + hide body preview (global) */
  graphDotNodes: boolean;

  /** Sidebar section expand/collapse state (persisted) */
  sidebarSections: SidebarSections;

  // Actions
  openRepository: (path: string) => Promise<void>;
  loadRecentRepos: () => Promise<void>;
  removeFromRecentRepos: (path: string) => Promise<void>;
  loadStatus: () => Promise<void>;
  loadWorktrees: () => Promise<void>;
  suggestedWorktreePath: (branch: string) => Promise<string>;
  addWorktree: (worktreePath: string, branch: string) => Promise<void>;
  removeWorktree: (worktreePath: string, force?: boolean) => Promise<void>;
  pruneWorktrees: () => Promise<void>;
  revealWorktree: (worktreePath: string) => Promise<void>;
  refreshActiveDiff: () => Promise<void>;
  checkout: (name: string) => Promise<void>;
  stashAndProceed: () => Promise<void>;
  discardAndProceed: () => Promise<void>;
  cancelDirtyAction: () => void;
  resetLocalToRemote: () => Promise<void>;
  cancelRemoteCheckout: () => void;
  cancelForcePending: () => void;
  createBranch: (name: string) => Promise<void>;
  fetch: () => Promise<void>;
  pull: () => Promise<void>;
  push: () => Promise<void>;
  selectCommit: (id: string | null) => Promise<void>;
  selectFile: (path: string, staged: boolean) => Promise<void>;
  selectCommitFile: (commitId: string, filePath: string) => Promise<void>;
  clearDiff: () => void;
  clearSelection: () => void;
  setDiffLoading: (loading: boolean) => void;
  /** Load a deferred large diff (user clicked "Load anyway") */
  loadPendingDiff: () => Promise<void>;
  stage: (paths: string[]) => Promise<void>;
  unstage: (paths: string[]) => Promise<void>;
  /** `includeStaged` false (Unstaged list) keeps staged changes; true reverts to HEAD. */
  discard: (paths: string[], includeStaged: boolean) => Promise<void>;
  discardAll: () => Promise<void>;
  resolveOurs: (filePath: string) => Promise<void>;
  resolveTheirs: (filePath: string) => Promise<void>;
  stageHunk: (filePath: string, hunkIndex: number) => Promise<void>;
  unstageHunk: (filePath: string, hunkIndex: number) => Promise<void>;
  stageLines: (filePath: string, selections: HunkLineSelection[]) => Promise<void>;
  unstageLines: (filePath: string, selections: HunkLineSelection[]) => Promise<void>;
  loadConflictContents: (filePath: string) => Promise<void>;
  resolveConflictManual: (filePath: string, content: string) => Promise<void>;
  commit: (message: string, amend?: boolean) => Promise<void>;
  rewordCommit: (commitId: string, message: string) => Promise<void>;
  setFilterInput: (value: string) => void;
  setFilterQuery: (query: string) => void;
  /** Clear both the filter input and the debounced query immediately. */
  clearFilter: () => void;
  setCommitMessage: (msg: string) => void;
  setCommitDescription: (desc: string) => void;
  setUnseenFiles: (unseen: RepoState["unseenFiles"]) => void;
  setAmendMode: (on: boolean) => void;
  loadStashes: () => Promise<void>;
  selectStash: (index: number) => Promise<void>;
  selectStashFile: (index: number, filePath: string) => Promise<void>;
  pushStash: (message?: string) => Promise<void>;
  applyStash: (index: number) => Promise<void>;
  popStash: (index: number) => Promise<void>;
  dropStash: (index: number) => Promise<void>;
  loadTags: () => Promise<void>;
  createNewTag: (name: string, commit?: string, message?: string) => Promise<void>;
  deleteExistingTag: (name: string) => Promise<void>;
  pushExistingTag: (name: string) => Promise<void>;

  forcePush: () => Promise<void>;
  cancelForcePush: () => void;
  resetTo: (commitId: string, mode: "soft" | "hard") => Promise<void>;
  cherryPick: (commitId: string) => Promise<void>;
  rebaseOnto: (targetBranch: string) => Promise<void>;
  mergeInto: (target: string) => Promise<void>;
  deleteBranch: (name: string, force?: boolean) => Promise<void>;
  revertCommit: (commitId: string) => Promise<void>;
  checkoutDetached: (commitId: string) => Promise<void>;
  createBranchAt: (name: string, commitId: string) => Promise<void>;
  renameBranch: (oldName: string, newName: string, renameRemote?: boolean) => Promise<void>;
  deleteRemoteBranch: (remote: string, branch: string) => Promise<void>;
  setUpstream: (remoteBranch: string) => Promise<void>;
  stashFiles: (paths: string[], message?: string) => Promise<void>;
  showInFolder: (filePath: string) => Promise<void>;
  openInEditor: (filePath: string) => Promise<void>;
  deleteFile: (filePath: string) => Promise<void>;
  abortOperation: () => Promise<void>;
  continueOperation: (message?: string) => Promise<void>;
  loadConflictState: () => Promise<void>;
  loadRebaseProgress: () => Promise<void>;
  loadUndoAction: () => Promise<void>;
  undo: () => Promise<void>;

  /** Reload all repo data — called by file watcher Refs/Head events */
  reloadAll: () => Promise<void>;

  // Git identity
  loadGitIdentity: () => Promise<void>;

  // Forge actions
  loadForgeStatus: () => Promise<void>;
  loadPrForBranch: (branch: string) => Promise<void>;
  saveForgeToken: (host: string, token: string) => Promise<void>;
  deleteForgeToken: (host: string) => Promise<void>;
  openPr: (url: string) => Promise<void>;

  // UI settings (persisted)
  setFileViewMode: (mode: "flat" | "tree") => void;
  loadFileViewMode: () => Promise<void>;
  setDiffViewMode: (mode: "unified" | "side-by-side") => void;
  setImageDiffViewMode: (mode: "unified" | "side-by-side" | "swipe") => void;
  setDiffWrapLines: (on: boolean) => void;
  setDiffUnitySemantic: (on: boolean) => void;
  setDiffExpandContext: (on: boolean) => void;
  setConflictShowBase: (on: boolean) => void;
  loadDiffPreferences: () => Promise<void>;
  setGraphColumnVisibility: (v: GraphColumnVisibility) => void;
  setGraphDateFormat: (f: DateFormatId) => void;
  setGraphDensity: (d: GraphDensity) => void;
  setGraphDotNodes: (on: boolean) => void;
  loadGraphPreferences: () => Promise<void>;
  setSidebarSection: (section: keyof SidebarSections, open: boolean) => void;
  loadSidebarPreferences: () => Promise<void>;

  // CI actions
  loadCiPipelines: () => Promise<void>;
  toggleCiPipeline: (pipelineId: number) => void;
  toggleCiSourceFilter: (source: string) => void;
  loadCiJobLog: (jobId: number) => Promise<void>;
  clearCiJobLog: () => void;
  startCiPolling: () => void;
  stopCiPolling: () => void;

  // LFS actions
  loadLfsInfo: (full?: boolean) => Promise<void>;
  loadClaudeAvailable: () => Promise<void>;
  setAiModel: (model: string) => void;
  setSuggestBody: (on: boolean) => void;
  initializeLfs: () => Promise<void>;
  trackLfsPattern: (pattern: string) => Promise<void>;
  untrackLfsPattern: (pattern: string) => Promise<void>;
  pruneLfsObjects: () => Promise<void>;
}

/**
 * Bumped whenever a repo-data read starts (fetchRepoData, repo open). A
 * background reload compares it against its own start value and drops its
 * whole set() if a newer read began meanwhile — otherwise a watcher reload
 * started mid-commit (old commits + new branch tips) can resolve after the
 * commit's own refresh and wipe the new commit and HEAD badge from the graph.
 */
let repoReadSeq = 0;

/** Fetch commits + branches + ref MRU without calling set(). Callers merge into their own set(). */
async function fetchRepoData(): Promise<Partial<RepoState>> {
  repoReadSeq++;
  const [data, branchList, mruList, worktreeList, marks] = await Promise.all([
    getCommits(),
    getBranches(),
    getRefMru().catch(() => [] as Array<[string, number]>),
    // `worktree add` writes under .git/worktrees/, which the non-recursive
    // .git watch never sees — so worktrees refresh with every other ref read
    // rather than waiting on a file event.
    getWorktrees().catch(() => [] as WorktreeInfo[]),
    getBriefMarks().catch(() => ({})),
  ]);
  const head = branchList.find((b) => b.is_head);
  return {
    commits: data.commits,
    edges: data.edges,
    totalLanes: data.total_lanes,
    headCommitId: data.head_commit_id,
    branches: branchList,
    refMru: new Map(mruList),
    currentBranch: head?.name ?? null,
    worktrees: worktreeList,
    briefMarks: marks,
  };
}

/**
 * Switch with a dirty tree: stash the WIP, then run `switchCmd`. The WIP stays
 * stashed. The stash message is the marker `autostash_switch_origin`
 * (repository.rs) reads so a single undo switches back and pops it.
 * `target` must be what git records as the checkout target in the reflog
 * (local branch name or full sha).
 */
async function autostashSwitch(
  set: (state: Partial<RepoState>) => void,
  get: StoreGet,
  target: string,
  label: string,
  switchCmd: () => Promise<unknown>,
): Promise<void> {
  // A second click while the first switch runs would act on stale statuses.
  if (get().isLoading) return;
  const { currentBranch, headCommitId } = get();
  set({ isLoading: true, error: null });
  const ms = new MultiStepAction(`Stash & ${label}`, ["git stash push", label], "Stash Changes");
  try {
    ms.startStep(0);
    const stashCount = (await getStashes()).length;
    await stashPushCmd(`prefetch-autostash → ${target}`);
    ms.completeStep(0);
    ms.startStep(1);
    try {
      await switchCmd();
    } catch (e) {
      // Pop the WIP back only if the switch really didn't happen (a failing
      // post-checkout hook errors after HEAD moved) and the push really made
      // stash@{0} (it's a no-op on a tree that turned out clean).
      const [repoData, stashList] = await Promise.all([fetchRepoData(), getStashes()]);
      const moved = repoData.currentBranch !== currentBranch || repoData.headCommitId !== headCommitId;
      if (stashList.length <= stashCount) throw e;
      const kept = new Error(`${errorMessage(e)}\nYour changes are kept in stash@{0}.`);
      if (moved) throw kept;
      await stashPopCmd(0).catch(() => {
        throw kept;
      });
      throw e;
    }
    ms.completeStep(1);
    ms.finish();
    const [repoData, statuses, stashList] = await Promise.all([fetchRepoData(), getFileStatus(), getStashes()]);
    set({
      ...repoData,
      isLoading: false,
      fileStatuses: statuses,
      stashes: stashList,
      selectedFilePath: null,
      activeDiff: null,
    });
  } catch (e) {
    const failIdx = ms.runningStepIndex();
    ms.failStep(failIdx >= 0 ? failIdx : 0, errorMessage(e));
    set({ isLoading: false });
    try {
      const [repoData, statuses, stashList] = await Promise.all([fetchRepoData(), getFileStatus(), getStashes()]);
      set({ ...repoData, fileStatuses: statuses, stashes: stashList });
    } catch { /* stale UI is acceptable in error recovery */ }
  }
}

function operationLabel(op: string, target: string): string {
  switch (op) {
    case "pull": return "Pull";
    case "merge": return `Merge ${target}`;
    case "cherry-pick": return `Cherry-pick ${target.slice(0, 7)}`;
    case "revert": return `Revert ${target.slice(0, 7)}`;
    default: return op;
  }
}

type StoreGet = () => RepoState;

async function retryOperation(get: StoreGet, operation: string, targetName: string): Promise<void> {
  switch (operation) {
    case "pull": await get().pull(); break;
    case "merge": await get().mergeInto(targetName); break;
    case "cherry-pick": await get().cherryPick(targetName); break;
    case "revert": await get().revertCommit(targetName); break;
  }
}

export const useRepoStore = create<RepoState>()((set, get) => ({
  repoPath: null,
  repoName: null,
  commits: [],
  edges: [],
  totalLanes: 0,
  headCommitId: null,
  branches: [],
  refMru: new Map(),
  currentBranch: null,
  selectedCommitId: null,
  isLoading: false,
  error: null,
  fileStatuses: [],
  selectedFilePath: null,
  selectedFileStaged: false,
  activeDiff: null,
  diffLoading: false,
  largeDiffPending: null,
  commitFiles: [],
  commitFilesLoading: false,
  wipBriefs: { briefs: [], errors: [] },
  commitBrief: null,
  detailTab: "brief",
  story: null,
  filterInput: "",
  filterQuery: "",
  commitMessage: "",
  commitDescription: "",
  unseenFiles: null,
  amendMode: false,
  stashes: [],
  selectedStashIndex: null,
  tags: [],
  worktrees: [],
  briefMarks: {},
  forcePushPending: false,
  conflictState: null,
  conflictContents: null,
  conflictOutputText: null,
  conflictAutoResolvedFiles: new Map(),
  rebaseProgress: null,
  dirtyActionPending: null,
  remoteCheckoutPending: null,
  forcePending: null,
  undoInfo: null,
  lastUndoTime: 0,
  recentRepos: [],
  lfsInfo: null,
  claudeAvailable: false,
  aiModel: "opus",
  suggestBody: false,
  gitIdentity: null,
  forgeStatus: null,
  prCache: {},
  ciPipelines: [],
  ciJobsMap: {},
  ciHiddenSources: new Set(),
  ciSelectedPipelineId: null,
  ciSelectedJobId: null,
  ciJobLog: null,
  ciLoading: false,
  ciPolling: false,
  fileViewMode: "flat",
  diffViewMode: "unified",
  imageDiffViewMode: "side-by-side",
  diffWrapLines: true,
  diffUnitySemantic: true,
  diffExpandContext: false,
  conflictShowBase: false,
  graphColumnVisibility: { sha: false, author: false, date: false },
  graphDateFormat: "short",
  graphDensity: "comfortable",
  graphDotNodes: false,
  sidebarSections: { ...DEFAULT_SIDEBAR_SECTIONS },

  openRepository: async (path: string) => {
    // Skip if this repo is already open
    if (get().repoPath === path && get().commits.length > 0) return;
    // Stop CI polling before switching repos
    get().stopCiPolling();
    // Clear avatar caches so forge lookups retry with fresh tokens
    import("@/lib/avatar-cache").then((m) => m.clearAvatarCache()).catch(() => {});
    // Clear all previous repo state before loading new one
    set({
      isLoading: true,
      error: null,
      commits: [],
      edges: [],
      totalLanes: 0,
      headCommitId: null,
      branches: [],
      currentBranch: null,
      fileStatuses: [],
      stashes: [],
      tags: [],
      worktrees: [],
      briefMarks: {},
      selectedCommitId: null,
      selectedStashIndex: null,
      selectedFilePath: null,
      activeDiff: null,
      largeDiffPending: null,
      diffLoading: false,
      commitFiles: [],
      commitFilesLoading: false,
      wipBriefs: { briefs: [], errors: [] },
      commitBrief: null,
      story: null,
      commitMessage: "",
      commitDescription: "",
      unseenFiles: null,
      amendMode: false,
      lfsInfo: null,
      forgeStatus: null,
      gitIdentity: null,
      // Clear CI state — otherwise the previous repo's pipelines linger when the
      // new repo has no forge token (loadCiPipelines early-returns) or no pipelines.
      ciPipelines: [],
      ciJobsMap: {},
      ciSelectedPipelineId: null,
      ciSelectedJobId: null,
      ciJobLog: null,
      ciLoading: false,
      forcePending: null,
    });
    try {
      // openRepo MUST complete first — it sets up Rust-side state (watcher,
      // fetcher, repo_path) that all subsequent IPC commands depend on.
      const name = await openRepo(path);
      set({ repoPath: path, repoName: name });

      // Import profile store early so autoSwitch can run in the parallel batch
      const { useProfileStore } = await import("@/stores/profile-store");

      // Launch ALL independent data loads in a single parallel batch.
      // Previously these ran as two sequential rounds (commits/branches first,
      // then status/stashes/tags), adding 200-500ms of dead wait time.
      repoReadSeq++; // drops any in-flight background reload of the previous repo
      const [, data, branchList, statuses, stashList, tagList, undoAction, conflict, worktreeList, marks] = await Promise.all([
        useProfileStore.getState().autoSwitchForRepo(path),
        getCommits(),
        getBranches(),
        getFileStatus(),
        getStashes(),
        getTags(),
        getUndoAction(),
        getConflictState(),
        getWorktrees().catch(() => [] as WorktreeInfo[]),
        getBriefMarks().catch(() => ({})),
      ]);
      const head = branchList.find((b) => b.is_head);

      // Single set() call for all core data — avoids intermediate re-renders
      // that previously caused the canvas to redraw 2-3 times during load.
      set({
        isLoading: false,
        commits: data.commits,
        edges: data.edges,
        totalLanes: data.total_lanes,
        headCommitId: data.head_commit_id,
        branches: branchList,
        currentBranch: head?.name ?? null,
        fileStatuses: statuses,
        stashes: stashList,
        tags: tagList,
        worktrees: worktreeList,
        briefMarks: marks,
        undoInfo: undoAction,
        conflictState: conflict,
      });
      if (conflict?.in_progress) {
        analyzeConflictFiles(statuses, set).catch(() => {});
        autoSelectFirstConflict(statuses, get);
      }

      // Load LFS, forge, and identity info after core data (non-blocking, fire-and-forget)
      Promise.all([
        get().loadLfsInfo(),
        get().loadForgeStatus(),
        get().loadGitIdentity(),
      ]).catch((e) => console.warn("Background load failed:", e));
      // Track in recent repos + save as last opened (fire-and-forget)
      const activeProfile = useProfileStore.getState().activeProfile;
      Promise.all([
        addRecentRepo(path, name, activeProfile?.id ?? null).then(() => get().loadRecentRepos()),
        setUiState("last_repo_path", path),
      ]).catch((e) => console.warn("Recent repo tracking failed:", e));
    } catch (e) {
      const msg = errorMessage(e);
      set({ isLoading: false, error: msg });
      showError("Open Repository", msg);
    }
  },

  loadWorktrees: async () => {
    try {
      set({ worktrees: await getWorktrees() });
    } catch (e) {
      showError("Load Worktrees", e);
    }
  },

  suggestedWorktreePath: async (branch: string) => suggestWorktreePath(branch),

  addWorktree: async (worktreePath: string, branch: string) => {
    if (blockedByOperation(get, "create a worktree")) return;
    set({ isLoading: true });
    try {
      await addWorktreeCmd(worktreePath, branch);
      // Refreshes branches too — the new worktree claims `branch`, so its badge
      // and the checkout guard both need the updated worktree_path.
      set({ ...(await fetchRepoData()), isLoading: false });
      showSuccess("Create Worktree", `Created worktree for ${branch} at ${worktreePath}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Create Worktree", e);
    }
  },

  removeWorktree: async (worktreePath: string, force = false) => {
    if (blockedByOperation(get, "remove a worktree")) return;
    const { repoPath } = get();
    set({ isLoading: true });
    try {
      await removeWorktreeCmd(worktreePath, force);
      set({ ...(await fetchRepoData()), isLoading: false });
      showSuccess("Remove Worktree", `Removed worktree ${worktreePath}`);
    } catch (e) {
      set({ isLoading: false });
      const message = errorMessage(e);
      // Git refuses to remove a locked or dirty worktree and points at the
      // double -f that overrides it — confirm that instead of the raw fatal.
      if (!force && (message.includes("locked working tree") || message.includes("contains modified"))) {
        // Dropped if the repo changed meanwhile — force must not hit another repo.
        if (get().repoPath === repoPath) set({ forcePending: { kind: "worktree", target: worktreePath } });
      } else {
        showError("Remove Worktree", message);
      }
    }
  },

  pruneWorktrees: async () => {
    if (blockedByOperation(get, "prune worktrees")) return;
    try {
      const out = (await pruneWorktreesCmd()).trim();
      set(await fetchRepoData());
      // `run_git` substitutes the literal "Done" when a command prints nothing,
      // which is what `worktree prune -v` does when there was nothing to prune.
      const pruned = out && out !== "Done" ? out : "Nothing to prune";
      showSuccess("Prune Worktrees", pruned);
    } catch (e) {
      showError("Prune Worktrees", e);
    }
  },

  revealWorktree: async (worktreePath: string) => {
    try {
      await showWorktreeInFolder(worktreePath);
    } catch (e) {
      showError("Reveal Worktree", e);
    }
  },

  loadStatus: async () => {
    try {
      const [statuses, wip] = await Promise.all([getFileStatus(), getWipBriefs()]);
      // Drafts change independently of the file list (an agent rewrites its
      // draft after the edits), so they're compared on their own.
      if (JSON.stringify(wip) !== JSON.stringify(get().wipBriefs)) {
        set({ wipBriefs: wip });
      }
      // Refresh the active diff even when the file list hasn't changed — an
      // in-place edit (typo fix etc.) leaves additions/deletions unchanged but
      // still mutates content, and the diff viewer needs to reflect it.
      get().refreshActiveDiff();
      refreshWorktreeStory(get, set);
      // Skip state update if nothing changed — avoids an unnecessary React
      // re-render on every 5-second poll when no files have been modified.
      const current = get().fileStatuses;
      if (
        statuses.length === current.length &&
        statuses.every(
          (s, i) =>
            s.path === current[i].path &&
            s.status_type === current[i].status_type &&
            s.is_staged === current[i].is_staged &&
            s.additions === current[i].additions &&
            s.deletions === current[i].deletions,
        )
      ) {
        return;
      }
      set({ fileStatuses: statuses });
    } catch (e) {
      showError("Load Status", e);
    }
  },

  refreshActiveDiff: async () => {
    const {
      selectedFilePath,
      selectedFileStaged,
      selectedCommitId,
      selectedStashIndex,
      activeDiff,
      diffLoading,
      largeDiffPending,
    } = get();
    // No active file, fresh diff fetch already in flight, viewing immutable
    // history (commits/stashes don't change), or large-diff guard not loaded —
    // nothing to refresh.
    if (refreshDiffInFlight) return;
    if (!selectedFilePath || diffLoading || largeDiffPending) return;
    if (selectedCommitId || selectedStashIndex != null) return;
    refreshDiffInFlight = true;
    try {
      const newDiff = await getFileDiff(selectedFilePath, selectedFileStaged);
      // Guard against the user switching files mid-fetch — don't clobber a
      // newer selection with stale poll results.
      const after = get();
      if (
        after.selectedFilePath !== selectedFilePath ||
        after.selectedFileStaged !== selectedFileStaged ||
        after.selectedCommitId != null ||
        after.selectedStashIndex != null
      ) {
        return;
      }
      if (!activeDiff || diffSignature(newDiff) !== diffSignature(activeDiff)) {
        set({ activeDiff: newDiff });
      }
    } catch {
      // File may no longer exist or no longer be modified — leave the
      // current diff in place rather than flashing an error toast every 5s.
    } finally {
      refreshDiffInFlight = false;
    }
  },

  checkout: async (name: string) => {
    if (blockedByOperation(get, "switch branches")) return;
    const { currentBranch, branches, fileStatuses } = get();
    if (name === currentBranch) return;

    // Smart remote branch handling: strip origin/ and check for local counterpart
    const remotePrefix = name.match(/^([^/]+)\//)?.[0];
    const isRemote = branches.some((b) => b.is_remote && b.name === name);

    // A branch checked out in another worktree can't be checked out here — git
    // exits 128. Guard the branch that will ACTUALLY be checked out: every path
    // below resolves a remote ref to its local counterpart ("origin/feat" ->
    // "feat") before checking out, so guarding the raw `name` would let remote
    // refs through. This runs before the auto-stash, which is what keeps it
    // from stashing the working tree for a checkout that could never succeed.
    const targetLocal = isRemote && remotePrefix ? name.slice(remotePrefix.length) : name;
    const heldBy = branches.find((b) => !b.is_remote && b.name === targetLocal)?.worktree_path;
    if (heldBy) {
      toast.error(`'${targetLocal}' is checked out in another worktree`, {
        description: heldBy,
        duration: 10000,
      });
      return;
    }

    // If target is the remote counterpart of the current branch, always show
    // the reset dialog — even with a dirty tree (resetLocalToRemote stashes it)
    if (isRemote && targetLocal === currentBranch) {
      set({ remoteCheckoutPending: { localName: targetLocal, remoteName: name, alreadyOnLocal: true } });
      return;
    }

    // Dirty tree: stash the WIP and switch. A remote ref lands on its local
    // counterpart (checking out "origin/x" itself would detach HEAD); git's
    // DWIM creates the tracking branch if there isn't one yet.
    if (fileStatuses.length > 0) {
      await autostashSwitch(set, get, targetLocal, `Checkout ${targetLocal}`, () => checkoutBranch(targetLocal));
      return;
    }

    if (isRemote && remotePrefix) {
      const localExists = branches.some((b) => !b.is_remote && b.name === targetLocal);

      if (localExists) {
        set({ remoteCheckoutPending: { localName: targetLocal, remoteName: name, alreadyOnLocal: false } });
        return;
      }

      // No local branch — auto-create tracking branch. Pass the bare name so
      // git's DWIM creates it (checking out the remote ref would detach HEAD).
      set({ isLoading: true, error: null });
      try {
        await checkoutBranch(targetLocal);
        const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
        set({ ...repoData, isLoading: false, fileStatuses: statuses });
        showSuccess("Checkout", `Checked out ${targetLocal} (tracking ${name})`);
      } catch (e) {
        set({ isLoading: false });
        showError("Checkout", e);
      }
      return;
    }

    // Local branch or tag — normal checkout
    set({ isLoading: true, error: null });
    try {
      await checkoutBranch(name);
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses });
      showSuccess("Checkout", `Checked out ${name}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Checkout", e);
    }
  },

  stashAndProceed: async () => {
    const pending = get().dirtyActionPending;
    if (!pending) return;
    const { operation, targetName } = pending;
    set({ dirtyActionPending: null, isLoading: true, error: null });

    const opLabel = operationLabel(operation, targetName);
    const ms = new MultiStepAction(`Stash & ${opLabel}`, ["git stash push", opLabel], "Stash Changes");
    try {
      ms.startStep(0);
      await stashPushCmd(`Auto-stash before ${operation}`);
      ms.completeStep(0);
      ms.startStep(1);
      ms.completeStep(1);
      ms.finish(1500);

      const freshStatuses = await getFileStatus();
      set({ isLoading: false, fileStatuses: freshStatuses });
      await retryOperation(get, operation, targetName);
    } catch (e) {
      const failIdx = ms.runningStepIndex();
      ms.failStep(failIdx >= 0 ? failIdx : 0, errorMessage(e));
      set({ isLoading: false });
      try {
        const [statuses, stashList] = await Promise.all([getFileStatus(), getStashes()]);
        set({ fileStatuses: statuses, stashes: stashList });
      } catch { /* stale UI is acceptable in error recovery */ }
    }
  },

  discardAndProceed: async () => {
    const pending = get().dirtyActionPending;
    if (!pending) return;
    const { operation, targetName } = pending;
    set({ dirtyActionPending: null, isLoading: true, error: null });

    const opLabel = operationLabel(operation, targetName);
    const ms = new MultiStepAction(`Discard & ${opLabel}`, ["Discard changes", opLabel], "Discard");
    try {
      ms.startStep(0);
      await discardAllCmd();
      ms.completeStep(0);
      ms.startStep(1);
      ms.completeStep(1);
      ms.finish(1500);

      const freshStatuses = await getFileStatus();
      set({ isLoading: false, fileStatuses: freshStatuses });
      await retryOperation(get, operation, targetName);
    } catch (e) {
      const failIdx = ms.runningStepIndex();
      ms.failStep(failIdx >= 0 ? failIdx : 0, errorMessage(e));
      set({ isLoading: false });
    }
  },

  cancelDirtyAction: () => set({ dirtyActionPending: null }),

  resetLocalToRemote: async () => {
    const pending = get().remoteCheckoutPending;
    if (!pending) return;
    const { localName, remoteName } = pending;
    set({ remoteCheckoutPending: null });

    // reset --hard destroys the working tree, so WIP gets stashed first. Read
    // the status fresh (the tree may have changed while the dialog was open)
    // and refuse to reset at all if it can't be read.
    let dirty: boolean;
    try {
      dirty = (await getFileStatus()).length > 0;
    } catch (e) {
      showError("Reset", e);
      return;
    }
    if (dirty) {
      await autostashSwitch(set, get, localName, `Reset ${localName} to ${remoteName}`, async () => {
        await checkoutBranch(localName);
        await resetToCommitCmd(remoteName, "--hard");
      });
      return;
    }

    set({ isLoading: true, error: null });
    // Two distinct git commands in sequence — surface them as a multi-step toast.
    const ms = new MultiStepAction(`Reset ${localName} to ${remoteName}`, [
      `git checkout ${localName}`,
      `git reset --hard ${remoteName}`,
    ], "Reset");
    try {
      ms.startStep(0);
      await checkoutBranch(localName);
      ms.completeStep(0);

      ms.startStep(1);
      await resetToCommitCmd(remoteName, "--hard");
      ms.completeStep(1);
      ms.finish();

      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses });
    } catch (e) {
      const failIdx = ms.runningStepIndex();
      ms.failStep(failIdx >= 0 ? failIdx : 0, errorMessage(e));
      set({ isLoading: false });
    }
  },

  cancelRemoteCheckout: () => set({ remoteCheckoutPending: null }),
  cancelForcePending: () => set({ forcePending: null }),

  createBranch: async (name: string) => {
    if (blockedByOperation(get, "create a branch")) return;
    try {
      await createBranchCmd(name);
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, fileStatuses: statuses });
      showSuccess("Create Branch", `Created and checked out ${name}`);
    } catch (e) {
      showError("Create Branch", e);
    }
  },

  fetch: async () => {
    set({ isLoading: true });
    const toastId = toast.loading("Fetching...");
    const unlisten = await listen<string>("git_progress", (event) => {
      toast.loading(event.payload, { id: toastId });
    });
    try {
      await fetchRepo();
      const [repoData, tagList] = await Promise.all([fetchRepoData(), getTags()]);
      set({ ...repoData, tags: tagList, isLoading: false, prCache: {} }); // invalidate PR cache after fetch
      clearPrCacheCmd().catch(() => {});
      showSuccess("Fetch", "Fetch complete", { id: toastId });
      syncBriefNotes(false);
    } catch (e) {
      set({ isLoading: false });
      showError("Fetch", e, { id: toastId });
    } finally {
      unlisten();
    }
  },

  pull: async () => {
    if (blockedByOperation(get, "pull")) return;
    const { fileStatuses } = get();
    if (fileStatuses.length > 0) {
      set({ dirtyActionPending: { operation: "pull", targetName: "", changesCount: fileStatuses.length } });
      return;
    }
    set({ isLoading: true });
    const toastId = toast.loading("Pulling...");
    const unlisten = await listen<string>("git_progress", (event) => {
      toast.loading(event.payload, { id: toastId });
    });
    try {
      await pullRepo();
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses, prCache: {} }); // invalidate PR cache
      clearPrCacheCmd().catch(() => {});
      showSuccess("Pull", "Pull complete", { id: toastId });
      syncBriefNotes(false);
    } catch (e) {
      set({ isLoading: false });
      const { hookName, message } = parseError(e);
      if (hookName) {
        showError(`Hook '${hookName}' failed`, message, { id: toastId });
      } else {
        showError("Pull", message, { id: toastId });
      }
    } finally {
      unlisten();
    }
  },

  push: async () => {
    if (blockedByOperation(get, "push")) return;
    // Already diverged (e.g. after amend/rebase) — a plain push can only be
    // rejected, so go straight to the force-push confirmation.
    const head = get().branches.find((b) => b.is_head);
    if (head?.ahead && head.behind) {
      set({ forcePushPending: true });
      return;
    }
    set({ isLoading: true });
    const ms = new MultiStepAction("Push", ["git push", "Sync remote refs"], "Push");
    try {
      ms.startStep(0);
      await pushRepo();
      ms.completeStep(0);

      ms.startStep(1);
      await fetchRepo().catch(() => {});
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
      ms.completeStep(1);
      ms.finish();
      syncBriefNotes(true);

      // Kick off CI polling after successful push
      get().startCiPolling();
    } catch (e) {
      set({ isLoading: false });
      const { hookName, message } = parseError(e);
      const failIdx = ms.runningStepIndex();
      if (hookName) {
        ms.failStep(failIdx >= 0 ? failIdx : 0, `Hook '${hookName}' failed: ${message}`);
      } else if (message.includes("non-fast-forward") || message.includes("fetch first")) {
        // The force-push dialog explains the divergence. A failed toast here
        // has no auto-dismiss and would outlive a successful force push.
        ms.dismiss();
        set({ forcePushPending: true });
      } else {
        ms.failStep(failIdx >= 0 ? failIdx : 0, message);
      }
    }
  },

  forcePush: async () => {
    if (blockedByOperation(get, "force push")) return;
    set({ forcePushPending: false, isLoading: true });
    // Mirror push(): force push, then fetch to sync remote tracking refs.
    const ms = new MultiStepAction("Force push", ["git push --force", "Sync remote refs"], "Push");
    try {
      ms.startStep(0);
      await forcePushRepo();
      ms.completeStep(0);

      ms.startStep(1);
      await fetchRepo().catch(() => {});
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
      ms.completeStep(1);
      ms.finish();
      syncBriefNotes(true);
    } catch (e) {
      // Refetch even on failure — the graph may be stale from a prior
      // rebase or reset that never triggered a refresh.
      const repoData = await fetchRepoData().catch(() => ({}));
      set({ ...repoData, isLoading: false });
      const failIdx = ms.runningStepIndex();
      ms.failStep(failIdx >= 0 ? failIdx : 0, errorMessage(e));
    }
  },

  cancelForcePush: () => set({ forcePushPending: false }),

  selectCommit: async (id) => {
    set({
      selectedCommitId: id,
      selectedStashIndex: null,
      selectedFilePath: null,
      activeDiff: null,
      commitFiles: [],
      commitFilesLoading: !!id,
      commitBrief: null,
      story: null,
      ciSelectedJobId: null,
      ciJobLog: null,
    });
    if (id) {
      getCommitBrief(id)
        .then((brief) => {
          if (get().selectedCommitId === id) set({ commitBrief: brief });
        })
        .catch((e) => showError("Load Change Brief", e));
      try {
        const files = await getCommitFiles(id);
        if (get().selectedCommitId === id) {
          set({ commitFiles: files, commitFilesLoading: false });
        }
      } catch (e) {
        if (get().selectedCommitId === id) {
          set({ commitFilesLoading: false });
        }
        showError("Load Commit Files", e);
      }
    }
  },

  selectFile: async (path, staged) => {
    set({ selectedFilePath: path, selectedFileStaged: staged, selectedCommitId: null, commitFiles: [], commitFilesLoading: false, largeDiffPending: null });

    const totalChanges = isLargeDiff(get().fileStatuses, path);
    if (totalChanges) {
      // Large-diff guard takes priority in the view chain — safe to clear CI now
      set({ activeDiff: null, largeDiffPending: { path, staged, totalChanges }, ciSelectedJobId: null, ciJobLog: null });
      return;
    }

    set({ diffLoading: true });
    try {
      const diff = await getFileDiff(path, staged);
      // Clear CI state only when the diff is ready to display — avoids graph flash.
      // Image byte-loading shows its own spinner inside ImageDiffViewer, so the
      // global overlay clears as soon as the diff metadata arrives.
      set({ activeDiff: diff, diffLoading: false, ciSelectedJobId: null, ciJobLog: null });
    } catch (e) {
      set({ diffLoading: false });
      showError("Load Diff", e);
    }
  },

  selectCommitFile: async (commitId, filePath) => {
    set({ selectedFilePath: filePath, largeDiffPending: null });

    const totalChanges = isLargeDiff(get().commitFiles, filePath);
    if (totalChanges) {
      set({ activeDiff: null, largeDiffPending: { path: filePath, commitId, totalChanges }, ciSelectedJobId: null, ciJobLog: null });
      return;
    }

    set({ diffLoading: true });
    try {
      const diff = await getCommitFileDiff(commitId, filePath);
      set({ activeDiff: diff, diffLoading: false, ciSelectedJobId: null, ciJobLog: null });
    } catch (e) {
      set({ diffLoading: false });
      showError("Load Diff", e);
    }
  },

  clearDiff: () => set({ activeDiff: null, largeDiffPending: null, diffLoading: false, selectedFilePath: null, ciSelectedJobId: null, ciJobLog: null }),
  setDiffLoading: (loading) => set({ diffLoading: loading }),

  clearSelection: () =>
    set({
      selectedCommitId: null,
      selectedStashIndex: null,
      selectedFilePath: null,
      activeDiff: null,
      largeDiffPending: null,
      commitFiles: [],
      commitFilesLoading: false,
    }),

  loadPendingDiff: async () => {
    const pending = get().largeDiffPending;
    if (!pending) return;
    // Mark as loading — keep the guard visible with a spinner
    set({ largeDiffPending: { ...pending, loading: true }, diffLoading: true });
    try {
      let diff: FileDiff;
      if (pending.stashIndex !== undefined) {
        diff = await getStashFileDiff(pending.stashIndex, pending.path);
      } else if (pending.commitId) {
        diff = await getCommitFileDiff(pending.commitId, pending.path);
      } else {
        diff = await getFileDiff(pending.path, pending.staged ?? false);
      }
      set({ activeDiff: diff, largeDiffPending: null, diffLoading: false });
    } catch (e) {
      set({ largeDiffPending: null, diffLoading: false });
      showError("Load Diff", e);
    }
  },

  stage: async (paths) => {
    set({ isLoading: true });
    try {
      await stageFilesCmd(paths);
      await get().loadStatus();
      // Refresh diff if the staged file is currently selected
      const { selectedFilePath } = get();
      if (selectedFilePath && paths.includes(selectedFilePath)) {
        const diff = await getFileDiff(selectedFilePath, true);
        set({ activeDiff: diff, selectedFileStaged: true, isLoading: false });
      } else {
        set({ isLoading: false });
      }
    } catch (e) {
      set({ isLoading: false });
      showError("Stage", e);
    }
  },

  unstage: async (paths) => {
    set({ isLoading: true });
    try {
      // Staged renames occupy two index entries (delete old + add new);
      // reset both so the rename unstages cleanly.
      const byPath = new Map(get().fileStatuses.map((f) => [f.path, f]));
      const withRenameOrigins = paths.flatMap((p) => {
        const oldPath = byPath.get(p)?.old_path;
        return oldPath ? [p, oldPath] : [p];
      });
      await unstageFilesCmd(withRenameOrigins);
      await get().loadStatus();
      const { selectedFilePath } = get();
      if (selectedFilePath && paths.includes(selectedFilePath)) {
        const diff = await getFileDiff(selectedFilePath, false);
        set({ activeDiff: diff, selectedFileStaged: false, isLoading: false });
      } else {
        set({ isLoading: false });
      }
    } catch (e) {
      set({ isLoading: false });
      showError("Unstage", e);
    }
  },

  discard: async (paths, includeStaged) => {
    set({ isLoading: true });
    try {
      // Clear diff immediately so it disappears at the same time as the file
      // list. An Unstaged discard leaves the staged row (and its diff) in place.
      const { selectedFilePath, selectedFileStaged } = get();
      if (
        selectedFilePath &&
        paths.includes(selectedFilePath) &&
        (includeStaged || !selectedFileStaged)
      ) {
        set({ activeDiff: null, selectedFilePath: null, isLoading: true });
      }
      await discardFilesCmd(paths, includeStaged);
      await get().loadStatus();
      set({ isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Discard", e);
    }
  },

  discardAll: async () => {
    set({ isLoading: true });
    try {
      await discardAllCmd();
      await get().loadStatus();
      set({ activeDiff: null, selectedFilePath: null, isLoading: false });
      showSuccess("Discard All", "All changes discarded");
    } catch (e) {
      set({ isLoading: false });
      showError("Discard All", e);
    }
  },

  resolveOurs: async (filePath) => {
    set({ isLoading: true });
    try {
      await resolveOursCmd(filePath);
      await get().loadStatus();
      set({ isLoading: false });
      showSuccess("Resolve Conflict", `Resolved ${filePath.split("/").pop()} — kept ours`);
    } catch (e) {
      set({ isLoading: false });
      showError("Resolve Conflict", e);
    }
  },

  resolveTheirs: async (filePath) => {
    set({ isLoading: true });
    try {
      await resolveTheirsCmd(filePath);
      await get().loadStatus();
      set({ isLoading: false });
      showSuccess("Resolve Conflict", `Resolved ${filePath.split("/").pop()} — kept theirs`);
    } catch (e) {
      set({ isLoading: false });
      showError("Resolve Conflict", e);
    }
  },

  stageHunk: async (filePath, hunkIndex) => {
    set({ isLoading: true });
    try {
      const diff = get().activeDiff;
      if (!diff) { set({ isLoading: false }); return; }
      const patch = generateHunkPatch(diff, hunkIndex);
      if (!patch.trim()) { set({ isLoading: false }); return; }
      await stagePatchCmd(patch);
      await get().loadStatus();
      const newDiff = await getFileDiff(filePath, false);
      set({ activeDiff: newDiff, isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Stage Hunk", e);
    }
  },

  unstageHunk: async (filePath, hunkIndex) => {
    set({ isLoading: true });
    try {
      const diff = get().activeDiff;
      if (!diff) { set({ isLoading: false }); return; }
      const patch = generateHunkPatch(diff, hunkIndex);
      if (!patch.trim()) { set({ isLoading: false }); return; }
      await unstagePatchCmd(patch);
      await get().loadStatus();
      const newDiff = await getFileDiff(filePath, true);
      set({ activeDiff: newDiff, isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Unstage Hunk", e);
    }
  },

  stageLines: async (filePath, selections) => {
    set({ isLoading: true });
    try {
      const diff = get().activeDiff;
      if (!diff) { set({ isLoading: false }); return; }
      const lineKeys = new Set(selections.map((s) => `${s.hunkIndex}:${s.lineIndex}`));
      const patch = generatePatch(diff, lineKeys);
      if (!patch.trim()) { set({ isLoading: false }); return; }
      await stagePatchCmd(patch);
      await get().loadStatus();
      const newDiff = await getFileDiff(filePath, false);
      set({ activeDiff: newDiff, isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Stage Lines", e);
    }
  },

  unstageLines: async (filePath, selections) => {
    set({ isLoading: true });
    try {
      const diff = get().activeDiff;
      if (!diff) { set({ isLoading: false }); return; }
      const lineKeys = new Set(selections.map((s) => `${s.hunkIndex}:${s.lineIndex}`));
      const patch = generatePatch(diff, lineKeys);
      if (!patch.trim()) { set({ isLoading: false }); return; }
      await unstagePatchCmd(patch);
      await get().loadStatus();
      const newDiff = await getFileDiff(filePath, true);
      set({ activeDiff: newDiff, isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Unstage Lines", e);
    }
  },

  loadConflictContents: async (filePath) => {
    try {
      const contents = await getConflictContentsCmd(filePath);
      set({ conflictContents: contents });
    } catch (e) {
      showError("Load Conflict", e);
    }
  },

  resolveConflictManual: async (filePath, content) => {
    set({ isLoading: true });
    try {
      await resolveConflictManualCmd(filePath, content);
      await get().loadStatus();
      const autoMap = new Map(get().conflictAutoResolvedFiles);
      autoMap.delete(filePath);
      set({ conflictContents: null, conflictOutputText: null, conflictAutoResolvedFiles: autoMap, activeDiff: null, selectedFilePath: null, isLoading: false });
      showSuccess("Resolve Conflict", `Resolved ${filePath.split("/").pop()}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Resolve Conflict", e);
    }
  },

  commit: async (message, amend = false) => {
    if (!message.trim()) {
      toast.error("Commit message cannot be empty");
      return;
    }
    // Combine message + description (separated by blank line, git convention)
    const description = get().commitDescription.trim();
    const fullMessage = description ? `${message.trim()}\n\n${description}` : message.trim();
    set({ isLoading: true });
    try {
      await createCommit(fullMessage, amend);
      // The commit landed either way; a failed note is its own error.
      await attachCommitBrief().catch((e) => showError("Save Change Brief", e));
      // Clear the draft from localStorage before the state update, because
      // setting fileStatuses to [] may unmount CommitBox before its persist
      // effect can fire.
      const rp = get().repoPath;
      if (rp) localStorage.removeItem(`prefetch:commit_draft:${rp}`);
      const [repoData, statuses, wip] = await Promise.all([
        fetchRepoData(),
        getFileStatus(),
        getWipBriefs(),
      ]);
      set({
        ...repoData,
        isLoading: false,
        fileStatuses: statuses,
        wipBriefs: wip,
        commitMessage: "",
        commitDescription: "",
        unseenFiles: null,
        amendMode: false,
        selectedFilePath: null,
        activeDiff: null,
      });
      showSuccess("Commit", amend ? "Commit amended" : "Committed successfully");
    } catch (e) {
      set({ isLoading: false });
      const { hookName, message } = parseError(e);
      if (hookName) {
        showError(`Hook '${hookName}' failed`, message);
      } else {
        showError("Commit", message);
      }
    }
  },

  rewordCommit: async (commitId, message) => {
    if (blockedByOperation(get, "edit the commit message")) return;
    if (!message.trim()) {
      toast.error("Commit message cannot be empty");
      return;
    }
    set({ isLoading: true });
    try {
      const newSha = await rewordCommitCmd(commitId, message.trim());
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, fileStatuses: statuses, isLoading: false });
      // Every rewritten commit has a new SHA. Follow the reworded one to its
      // replacement; any other stale selection just gets cleared, so the detail
      // panel can't sit on a commit that no longer exists.
      const selected = get().selectedCommitId;
      if (selected === commitId) {
        await get().selectCommit(newSha);
      } else if (selected && !get().commits.some((c) => c.id === selected)) {
        await get().selectCommit(null);
      }
      showSuccess("Reword Commit", "Commit message updated");
    } catch (e) {
      set({ isLoading: false });
      showError("Reword Commit", e);
    }
  },

  setFilterInput: (value) => set({ filterInput: value }),
  setFilterQuery: (query) => set({ filterQuery: query }),
  clearFilter: () => set({ filterInput: "", filterQuery: "" }),
  setCommitMessage: (msg) => set({ commitMessage: msg }),
  setCommitDescription: (desc) => set({ commitDescription: desc }),
  setUnseenFiles: (unseenFiles) => set({ unseenFiles }),

  setAmendMode: (on) => {
    if (on) {
      // Pre-fill commit message/description from the HEAD commit
      const { headCommitId, commits } = get();
      const headCommit = commits.find((c) => c.id === headCommitId);
      if (headCommit) {
        set({
          amendMode: true,
          commitMessage: headCommit.message,
          commitDescription: headCommit.body,
        });
      } else {
        set({ amendMode: true });
      }
    } else {
      set({ amendMode: false, commitMessage: "", commitDescription: "" });
    }
  },

  selectStash: async (index) => {
    set({
      selectedStashIndex: index,
      selectedCommitId: null,
      selectedFilePath: null,
      activeDiff: null,
      commitFiles: [],
      commitFilesLoading: true,
      story: null,
      ciSelectedJobId: null,
      ciJobLog: null,
    });
    try {
      const files = await getStashFiles(index);
      if (get().selectedStashIndex === index) {
        set({ commitFiles: files, commitFilesLoading: false });
      }
    } catch (e) {
      if (get().selectedStashIndex === index) {
        set({ commitFilesLoading: false });
      }
      showError("Load Stash", e);
    }
  },

  selectStashFile: async (index, filePath) => {
    set({ selectedFilePath: filePath, largeDiffPending: null });

    const totalChanges = isLargeDiff(get().commitFiles, filePath);
    if (totalChanges) {
      set({ activeDiff: null, largeDiffPending: { path: filePath, stashIndex: index, totalChanges } });
      return;
    }

    set({ diffLoading: true });
    try {
      const diff = await getStashFileDiff(index, filePath);
      set({ activeDiff: diff, diffLoading: false });
    } catch (e) {
      set({ diffLoading: false });
      showError("Load Stash Diff", e);
    }
  },

  loadStashes: async () => {
    try {
      const stashList = await getStashes();
      set({ stashes: stashList });
    } catch (e) {
      showError("Load Stashes", e);
    }
  },

  pushStash: async (message?) => {
    if (blockedByOperation(get, "stash")) return;
    set({ isLoading: true });
    try {
      await stashPushCmd(message);
      const [statuses, stashList] = await Promise.all([
        getFileStatus(),
        getStashes(),
      ]);
      set({
        isLoading: false,
        fileStatuses: statuses,
        stashes: stashList,
        selectedFilePath: null,
        activeDiff: null,
      });
      showSuccess("Stash Changes", "Changes stashed");
    } catch (e) {
      set({ isLoading: false });
      showError("Stash Changes", e);
      try {
        const [statuses, stashList] = await Promise.all([getFileStatus(), getStashes()]);
        set({ fileStatuses: statuses, stashes: stashList });
      } catch { /* stale UI is acceptable in error recovery */ }
    }
  },

  applyStash: async (index) => {
    if (blockedByOperation(get, "apply a stash")) return;
    set({ isLoading: true });
    try {
      await stashApplyCmd(index);
      const statuses = await getFileStatus();
      set({ isLoading: false, fileStatuses: statuses });
      showSuccess("Apply Stash", "Stash applied (kept in stash list)");
    } catch (e) {
      set({ isLoading: false });
      showError("Apply Stash", e);
      // A conflicting apply still changed the tree.
      getFileStatus().then((statuses) => set({ fileStatuses: statuses })).catch(() => {});
    }
  },

  popStash: async (index) => {
    if (blockedByOperation(get, "pop a stash")) return;
    set({ isLoading: true });
    try {
      await stashPopCmd(index);
      const [statuses, stashList] = await Promise.all([
        getFileStatus(),
        getStashes(),
      ]);
      set({ isLoading: false, fileStatuses: statuses, stashes: stashList });
      showSuccess("Pop Stash", "Stash applied & removed from list");
    } catch (e) {
      set({ isLoading: false });
      showError("Pop Stash", e);
      // A conflicting pop still changed the tree (and kept the stash).
      getFileStatus().then((statuses) => set({ fileStatuses: statuses })).catch(() => {});
    }
  },

  dropStash: async (index) => {
    set({ isLoading: true });
    try {
      await stashDropCmd(index);
      const stashList = await getStashes();
      set({ isLoading: false, stashes: stashList });
      showSuccess("Drop Stash", "Stash dropped");
    } catch (e) {
      set({ isLoading: false });
      showError("Drop Stash", e);
    }
  },

  loadTags: async () => {
    try {
      const tagList = await getTags();
      set({ tags: tagList });
    } catch (e) {
      showError("Load Tags", e);
    }
  },

  createNewTag: async (name, commit?, message?) => {
    try {
      await createTagCmd(name, commit, message);
      const tagList = await getTags();
      set({ tags: tagList });
      showSuccess("Create Tag", `Tag "${name}" created`);
    } catch (e) {
      showError("Create Tag", e);
    }
  },

  deleteExistingTag: async (name) => {
    try {
      await deleteTagCmd(name);
      const tagList = await getTags();
      set({ tags: tagList });
      showSuccess("Delete Tag", `Tag "${name}" deleted`);
    } catch (e) {
      showError("Delete Tag", e);
    }
  },

  pushExistingTag: async (name) => {
    try {
      await pushTagCmd(name);
      showSuccess("Push Tag", `Tag "${name}" pushed`);
    } catch (e) {
      showError("Push Tag", e);
    }
  },

  resetTo: async (commitId, mode) => {
    if (blockedByOperation(get, "reset")) return;
    set({ isLoading: true });
    try {
      await resetToCommitCmd(commitId, `--${mode}`);
      const [repoData, statuses, stashList, tagList, undoAction, conflict] = await Promise.all([
        fetchRepoData(),
        getFileStatus(),
        getStashes(),
        getTags(),
        getUndoAction(),
        getConflictState(),
      ]);
      set({
        ...repoData,
        isLoading: false,
        fileStatuses: statuses,
        stashes: stashList,
        tags: tagList,
        undoInfo: undoAction,
        conflictState: conflict,
        selectedCommitId: null,
        activeDiff: null,
      });
      showSuccess("Reset", mode === "soft" ? "Reset (soft) — changes kept staged" : "Reset (hard) — working tree clean");
    } catch (e) {
      set({ isLoading: false });
      showError("Reset", e);
    }
  },

  cherryPick: async (commitId) => {
    if (blockedByOperation(get, "cherry-pick")) return;
    const { fileStatuses } = get();
    if (fileStatuses.length > 0) {
      set({ dirtyActionPending: { operation: "cherry-pick", targetName: commitId, changesCount: fileStatuses.length } });
      return;
    }
    set({ isLoading: true });
    try {
      await cherryPickCommit(commitId);
      const conflict = await reloadAfterMergeLike(set, get);
      if (conflict.in_progress) {
        toast.error("Cherry-pick has conflicts — resolve them, then continue or abort");
      } else {
        showSuccess("Cherry-pick", "Cherry-pick successful");
      }
    } catch (e) {
      await handleConflictError(e, "Cherry-pick", set, get);
    }
  },

  rebaseOnto: async (targetBranch) => {
    if (blockedByOperation(get, "rebase")) return;
    set({ isLoading: true });
    try {
      await rebaseOntoCmd(targetBranch);
      const conflict = await reloadAfterMergeLike(set, get);
      if (conflict.in_progress) {
        if (conflict.operation === "rebase") {
          const progress = await getRebaseProgressCmd().catch(() => null);
          set({ rebaseProgress: progress });
        }
        toast.error("Rebase has conflicts — resolve them, then continue or abort");
      } else {
        showSuccess("Rebase", `Rebased onto ${targetBranch}`);
      }
    } catch (e) {
      await handleConflictError(e, "Rebase", set, get, async () => {
        const conflict = await getConflictState().catch(() => null);
        if (conflict?.operation === "rebase") {
          const progress = await getRebaseProgressCmd().catch(() => null);
          set({ rebaseProgress: progress });
        }
      });
    }
  },

  mergeInto: async (target) => {
    if (blockedByOperation(get, "merge")) return;
    const { fileStatuses } = get();
    if (fileStatuses.length > 0) {
      set({ dirtyActionPending: { operation: "merge", targetName: target, changesCount: fileStatuses.length } });
      return;
    }
    set({ isLoading: true });
    try {
      await mergeBranchCmd(target);
      const conflict = await reloadAfterMergeLike(set, get);
      if (conflict.in_progress) {
        // Pre-fill commit message from MERGE_MSG
        const mergeMsg = await getMergeMessageCmd().catch(() => null);
        if (mergeMsg) set({ commitMessage: mergeMsg });
        toast.error("Merge has conflicts — resolve them, then continue or abort");
      } else {
        showSuccess("Merge", `Merged ${target}`);
      }
    } catch (e) {
      await handleConflictError(e, "Merge", set, get, async () => {
        const mergeMsg = await getMergeMessageCmd().catch(() => null);
        if (mergeMsg) set({ commitMessage: mergeMsg });
      });
    }
  },

  deleteBranch: async (name, force = false) => {
    if (blockedByOperation(get, "delete a branch")) return;
    const { repoPath } = get();
    set({ isLoading: true });
    try {
      await deleteBranchCmd(name, force);
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses });
      showSuccess("Delete Branch", `Deleted branch ${name}`);
    } catch (e) {
      set({ isLoading: false });
      const message = errorMessage(e);
      // If the branch has unmerged commits, git suggests -D
      if (message.includes("used by worktree")) {
        // Force can't help here — the worktree has to go first.
        toast.error(`'${name}' is checked out in another worktree`, {
          description: "Remove that worktree before deleting the branch.",
          duration: 10000,
        });
      } else if (!force && message.includes("not fully merged")) {
        if (get().repoPath === repoPath) set({ forcePending: { kind: "branch", target: name } });
      } else {
        showError("Delete Branch", message);
      }
    }
  },

  revertCommit: async (commitId) => {
    if (blockedByOperation(get, "revert")) return;
    const { fileStatuses } = get();
    if (fileStatuses.length > 0) {
      set({ dirtyActionPending: { operation: "revert", targetName: commitId, changesCount: fileStatuses.length } });
      return;
    }
    set({ isLoading: true });
    try {
      await revertCommitCmd(commitId);
      const conflict = await reloadAfterMergeLike(set, get);
      if (conflict.in_progress) {
        toast.error("Revert has conflicts — resolve them, then continue or abort");
      } else {
        showSuccess("Revert", `Reverted ${commitId.slice(0, 7)}`);
      }
    } catch (e) {
      await handleConflictError(e, "Revert", set, get);
    }
  },

  checkoutDetached: async (commitId) => {
    if (blockedByOperation(get, "check out a commit")) return;
    const { fileStatuses } = get();
    if (fileStatuses.length > 0) {
      await autostashSwitch(set, get, commitId, `Checkout ${commitId.slice(0, 7)}`, () => checkoutDetachedCmd(commitId));
      return;
    }
    set({ isLoading: true });
    try {
      await checkoutDetachedCmd(commitId);
      const [repoData, statuses] = await Promise.all([fetchRepoData(), getFileStatus()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses });
      showSuccess("Checkout Commit", `Checked out ${commitId.slice(0, 7)} (detached HEAD)`);
    } catch (e) {
      set({ isLoading: false });
      showError("Checkout Commit", e);
    }
  },

  createBranchAt: async (name, commitId) => {
    set({ isLoading: true });
    try {
      await createBranchAtCmd(name, commitId);
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
      showSuccess("Create Branch", `Created branch '${name}' at ${commitId.slice(0, 7)}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Create Branch", e);
    }
  },

  renameBranch: async (oldName, newName, renameRemote) => {
    if (blockedByOperation(get, "rename a branch")) return;
    set({ isLoading: true });
    try {
      if (renameRemote) {
        await renameBranchOnRemote(oldName, newName);
        showSuccess("Rename Branch", `Renamed '${oldName}' to '${newName}' (local + remote)`);
      } else {
        await renameBranchCmd(oldName, newName);
        showSuccess("Rename Branch", `Renamed '${oldName}' to '${newName}'`);
      }
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
    } catch (e) {
      set({ isLoading: false });
      showError("Rename Branch", e);
    }
  },

  deleteRemoteBranch: async (remote, branch) => {
    set({ isLoading: true });
    try {
      await deleteRemoteBranchCmd(remote, branch);
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
      showSuccess("Delete Remote Branch", `Deleted ${remote}/${branch} from remote`);
    } catch (e) {
      const msg = errorMessage(e);
      if (msg.includes("remote ref does not exist")) {
        const repoData = await fetchRepoData();
        set({ ...repoData, isLoading: false });
        showSuccess("Delete Remote Branch", `Remote branch ${remote}/${branch} already deleted`);
      } else {
        set({ isLoading: false });
        showError("Delete Remote Branch", msg);
      }
    }
  },

  setUpstream: async (remoteBranch) => {
    set({ isLoading: true });
    try {
      await setUpstreamCmd(remoteBranch);
      const repoData = await fetchRepoData();
      set({ ...repoData, isLoading: false });
      showSuccess("Set Upstream", `Upstream set to ${remoteBranch}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Set Upstream", e);
    }
  },

  stashFiles: async (paths, message) => {
    if (blockedByOperation(get, "stash files")) return;
    set({ isLoading: true });
    try {
      await stashPushFilesCmd(paths, message);
      const [statuses, stashList] = await Promise.all([getFileStatus(), getStashes()]);
      set({ isLoading: false, fileStatuses: statuses, stashes: stashList });
      showSuccess("Stash Files", paths.length === 1 ? "Stashed 1 file" : `Stashed ${paths.length} files`);
    } catch (e) {
      set({ isLoading: false });
      showError("Stash Files", e);
      try {
        const [statuses, stashList] = await Promise.all([getFileStatus(), getStashes()]);
        set({ fileStatuses: statuses, stashes: stashList });
      } catch { /* stale UI is acceptable in error recovery */ }
    }
  },

  showInFolder: async (filePath) => {
    try {
      await showInFolderCmd(filePath);
    } catch (e) {
      showError("Show in Folder", e);
    }
  },

  openInEditor: async (filePath) => {
    try {
      await openInEditorCmd(filePath);
    } catch (e) {
      showError("Open in Editor", e);
    }
  },

  deleteFile: async (filePath) => {
    set({ isLoading: true });
    try {
      const { selectedFilePath } = get();
      if (selectedFilePath === filePath) {
        set({ activeDiff: null, selectedFilePath: null });
      }
      await deleteFileCmd(filePath);
      await get().loadStatus();
      showSuccess("Delete File", `Deleted ${filePath.split("/").pop()}`);
    } catch (e) {
      set({ isLoading: false });
      showError("Delete File", e);
    }
  },

  abortOperation: async () => {
    set({ isLoading: true });
    try {
      await abortOperationCmd();
      const [repoData, statuses, conflict] = await Promise.all([fetchRepoData(), getFileStatus(), getConflictState()]);
      set({ ...repoData, isLoading: false, fileStatuses: statuses, conflictState: conflict, rebaseProgress: null, conflictAutoResolvedFiles: new Map() });
      showSuccess("Abort Operation", "Operation aborted");
    } catch (e) {
      set({ isLoading: false });
      showError("Abort Operation", e);
    }
  },

  continueOperation: async (message?: string) => {
    set({ isLoading: true });
    try {
      await continueOperationCmd(message);
      const conflict = await reloadAfterMergeLike(set, get);
      if (conflict.in_progress) {
        // Rebase advanced to next commit — load new progress
        if (conflict.operation === "rebase") {
          const progress = await getRebaseProgressCmd().catch(() => null);
          set({ rebaseProgress: progress });
        }
        toast.error("Still has conflicts — resolve remaining files");
      } else {
        set({ rebaseProgress: null });
        showSuccess("Continue Operation", "Operation completed");
      }
    } catch (e) {
      showError("Continue Operation", e);
      // Always refresh state after failure — the operation may have partially
      // succeeded (e.g. commit created but editor failed) or the rebase may
      // have completed despite the error.
      try {
        const [repoData, statuses, conflict] = await Promise.all([
          fetchRepoData(),
          getFileStatus().catch(() => []),
          getConflictState(),
        ]);
        set({ ...repoData, isLoading: false, fileStatuses: statuses, conflictState: conflict });
        if (conflict.in_progress) {
          analyzeConflictFiles(statuses as FileStatus[], set).catch(() => {});
          autoSelectFirstConflict(statuses as FileStatus[], get);
          if (conflict.operation === "rebase") {
            const progress = await getRebaseProgressCmd().catch(() => null);
            set({ rebaseProgress: progress });
          }
        } else {
          set({ rebaseProgress: null });
        }
      } catch {
        set({ isLoading: false }); /* state refresh is best-effort */
      }
    }
  },

  loadConflictState: async () => {
    if (!get().repoPath) return;
    try {
      const conflict = await getConflictState();
      set({ conflictState: conflict });
      // Auto-load rebase progress when rebase is detected
      if (conflict.in_progress && conflict.operation === "rebase") {
        const progress = await getRebaseProgressCmd().catch(() => null);
        set({ rebaseProgress: progress });
      } else {
        set({ rebaseProgress: null });
      }
    } catch {
      set({ conflictState: null, rebaseProgress: null });
    }
  },

  loadRebaseProgress: async () => {
    if (!get().repoPath) return;
    try {
      const progress = await getRebaseProgressCmd();
      set({ rebaseProgress: progress });
    } catch {
      set({ rebaseProgress: null });
    }
  },

  loadUndoAction: async () => {
    if (!get().repoPath) return;
    try {
      const action = await getUndoAction();
      set({ undoInfo: action });
    } catch {
      set({ undoInfo: null });
    }
  },

  undo: async () => {
    if (blockedByOperation(get, "undo")) return;
    const info = get().undoInfo;
    if (!info?.can_undo) return;
    // Disable undo immediately and record timestamp — the undo itself creates
    // a reflog entry, so we suppress undo refresh for a few seconds to prevent
    // an undo-of-undo loop. A new real action will re-enable it.
    set({ undoInfo: null, lastUndoTime: Date.now() });
    try {
      await undoLast();
      showSuccess("Undo", info.description);
    } catch (e) {
      showError("Undo", e);
    }
    // Refresh either way: a multi-step undo can fail after its first step.
    try {
      const [repoData, statuses, stashList] = await Promise.all([
        fetchRepoData(),
        getFileStatus(),
        getStashes(),
      ]);
      set({ ...repoData, fileStatuses: statuses, stashes: stashList });
    } catch { /* stale UI is acceptable in error recovery */ }
  },

  loadRecentRepos: async () => {
    try {
      const repos = await getRecentRepos();
      set({ recentRepos: repos });
    } catch {
      // DB not initialized yet — ignore
    }
  },

  removeFromRecentRepos: async (path) => {
    try {
      await removeRecentRepo(path);
      const repos = await getRecentRepos();
      set({ recentRepos: repos });
    } catch (e) {
      showError("Remove Recent Repository", e);
    }
  },

  reloadAll: async () => {
    if (!get().repoPath) return;
    try {
      // Skip undo refresh for 3s after an undo to prevent undo-of-undo loop
      const suppressUndo = Date.now() - get().lastUndoTime < 3000;
      // Single parallel batch + single set() to avoid double re-renders.
      // Previously reloadRepoData called set() first (canvas redraw), then
      // a second set() for status/stashes/tags (another canvas redraw).
      const repoDataP = fetchRepoData();
      const seq = repoReadSeq;
      const [repoData, statuses, stashList, tagList, undoAction, conflict] = await Promise.all([
        repoDataP,
        getFileStatus(),
        getStashes(),
        getTags(),
        suppressUndo ? Promise.resolve(null) : getUndoAction(),
        getConflictState(),
      ]);
      if (seq !== repoReadSeq) return; // a newer read started — its set() wins
      const update: Partial<RepoState> = { ...repoData, fileStatuses: statuses, stashes: stashList, tags: tagList, conflictState: conflict };
      if (undoAction !== null) {
        update.undoInfo = undoAction;
      }
      set(update);
      refreshWorktreeStory(get, set);
      if (conflict.in_progress) analyzeConflictFiles(statuses, set).catch(() => {});
    } catch {
      // Silently handle — these are background refreshes from the file watcher
    }
  },

  // ── Git identity ──────────────────────────────────────────────────────────

  loadGitIdentity: async () => {
    try {
      const identity = await getGitIdentityCmd();
      // If a profile is active, display the profile's identity instead of git config
      const { useProfileStore } = await import("@/stores/profile-store");
      const activeProfile = useProfileStore.getState().activeProfile;
      if (activeProfile) {
        set({
          gitIdentity: {
            name: activeProfile.user_name,
            email: activeProfile.user_email,
            source: "profile",
          },
        });
      } else {
        set({ gitIdentity: identity });
      }
    } catch {
      // Non-critical
    }
  },

  // ── Forge actions ──────────────────────────────────────────────────────────

  loadForgeStatus: async () => {
    try {
      const status = await getForgeStatus();
      set({ forgeStatus: status });
      const path = get().repoPath;
      if (path && status.kind) {
        updateRepoForgeInfo(
          path,
          status.kind,
          status.host ?? null,
          status.owner ?? null,
          status.repo ?? null,
        ).catch(() => {});
      }
    } catch {
      // Forge detection is non-critical
    }
  },

  loadPrForBranch: async (branch: string) => {
    // Skip if already in cache (value may be null = "no PR", which is valid)
    if (branch in get().prCache) return;
    try {
      const pr = await getPrForBranchCmd(branch);
      set((state) => ({ prCache: { ...state.prCache, [branch]: pr } }));
    } catch {
      // PR lookup is best-effort
    }
  },

  saveForgeToken: async (host: string, token: string) => {
    try {
      await saveForgeTokenCmd(host, token);
      showSuccess("Save Forge Token", "Token saved");
      await get().loadForgeStatus();
    } catch (e) {
      showError("Save Forge Token", e);
    }
  },

  deleteForgeToken: async (host: string) => {
    try {
      await deleteForgeTokenCmd(host);
      set({ prCache: {} });
      showSuccess("Delete Forge Token", "Token removed");
      await get().loadForgeStatus();
    } catch (e) {
      showError("Delete Forge Token", e);
    }
  },

  openPr: async (url: string) => {
    try {
      await openUrlCmd(url);
    } catch (e) {
      showError("Open Pull Request", e);
    }
  },

  // ── UI settings (persisted) ──────────────────────────────────────────────

  setDetailTab: (tab) => set({ detailTab: tab }),

  generateBrief: async (commitId) => {
    const { repoPath, aiModel } = get();
    const toastId = toast.loading("Writing Change Brief…");
    try {
      await generateBriefCmd(aiModel, commitId);
      if (get().repoPath !== repoPath) return;
      const [marks, brief] = await Promise.all([getBriefMarks(), getCommitBrief(commitId)]);
      set({
        briefMarks: marks,
        detailTab: "brief",
        ...(get().selectedCommitId === commitId ? { commitBrief: brief } : {}),
      });
      showSuccess("Generate brief", "Change Brief written", { id: toastId });
    } catch (e) {
      showError("Generate brief", e, { id: toastId });
    }
  },

  openStory: async (commitId, at) => {
    const pick = at?.pick ?? null;
    // Already loaded (shown, or kept for the Brief tab): show it there.
    const loaded = get().story;
    if (loaded?.commitId === commitId && loaded.story && !loaded.loading) {
      const focus = storyFocus(loaded.story, at);
      if (focus === undefined) {
        at?.fallback?.();
        return;
      }
      get().clearDiff();
      set({ story: { ...loaded, open: true, pick, focus } });
      return;
    }
    const seq = ++storySeq;
    get().clearDiff();
    const base: StoryState = {
      commitId,
      story: null,
      open: true,
      loading: true,
      error: null,
      pick,
      focus: null,
    };
    set({ story: base });
    const live = () => seq === storySeq && get().story?.commitId === commitId;
    try {
      const story = await readStory(commitId);
      const focus = story ? storyFocus(story, at) : undefined;
      // No story at hand, or none of this file in it: the regular diff.
      if (!story || focus === undefined) {
        if (live()) {
          get().closeStory();
          at?.fallback?.();
        }
        return;
      }
      if (live()) set({ story: { ...base, story, loading: false, focus } });
    } catch (e) {
      if (live()) set({ story: { ...base, loading: false, error: errorMessage(e) } });
      showError("Show story", e);
    }
  },

  peekStory: async (commitId) => {
    if (get().story?.commitId === commitId) return rereadStory(commitId, get, set);
    const seq = ++storySeq;
    const base: StoryState = {
      commitId,
      story: null,
      open: false,
      loading: true,
      error: null,
      pick: null,
      focus: null,
    };
    set({ story: base });
    const done = (patch: Partial<StoryState>) => {
      if (seq === storySeq && get().story?.commitId === commitId) set({ story: { ...base, loading: false, ...patch } });
    };
    try {
      done({ story: await readStory(commitId) });
    } catch (e) {
      // Not shown: the Brief tab just lists files, as without a story.
      done({ error: errorMessage(e) });
    }
  },

  closeStory: () => {
    storySeq++;
    const s = get().story;
    // A loaded story stays for the Brief tab's step lists.
    set({ story: s?.story ? { ...s, open: false, pick: null, focus: null } : null });
  },

  setFileViewMode: (mode) => {
    set({ fileViewMode: mode });
    setUiState("file_view_mode", mode).catch(() => {});
  },

  loadFileViewMode: async () => {
    try {
      const saved = await getUiState("file_view_mode");
      if (saved === "flat" || saved === "tree") {
        set({ fileViewMode: saved });
      }
    } catch {
      // DB might not be ready yet — use default
    }
  },

  setDiffViewMode: (mode) => {
    set({ diffViewMode: mode });
    setUiState("diff_view_mode", mode).catch(() => {});
  },

  setImageDiffViewMode: (mode) => {
    set({ imageDiffViewMode: mode });
    setUiState("image_diff_view_mode", mode).catch(() => {});
  },

  setDiffWrapLines: (on) => {
    set({ diffWrapLines: on });
    setUiState("diff_wrap_lines", on ? "true" : "false").catch(() => {});
  },

  setDiffUnitySemantic: (on) => {
    set({ diffUnitySemantic: on });
    setUiState("diff_unity_semantic", on ? "true" : "false").catch(() => {});
  },

  setDiffExpandContext: (on) => {
    set({ diffExpandContext: on });
    setUiState("diff_expand_context", on ? "true" : "false").catch(() => {});
  },

  setConflictShowBase: (on) => {
    set({ conflictShowBase: on });
    setUiState("conflict_show_base", on ? "true" : "false").catch(() => {});
  },

  loadDiffPreferences: async () => {
    try {
      const [viewMode, imageViewMode, wrapLines, expandContext, showBase, unitySemantic] = await Promise.all([
        getUiState("diff_view_mode"),
        getUiState("image_diff_view_mode"),
        getUiState("diff_wrap_lines"),
        getUiState("diff_expand_context"),
        getUiState("conflict_show_base"),
        getUiState("diff_unity_semantic"),
      ]);
      const update: Partial<RepoState> = {};
      if (viewMode === "unified" || viewMode === "side-by-side") {
        update.diffViewMode = viewMode;
      }
      if (imageViewMode === "unified" || imageViewMode === "side-by-side" || imageViewMode === "swipe") {
        update.imageDiffViewMode = imageViewMode;
      }
      if (wrapLines === "true" || wrapLines === "false") {
        update.diffWrapLines = wrapLines === "true";
      }
      if (expandContext === "true" || expandContext === "false") {
        update.diffExpandContext = expandContext === "true";
      }
      if (showBase === "true" || showBase === "false") {
        update.conflictShowBase = showBase === "true";
      }
      if (unitySemantic === "true" || unitySemantic === "false") {
        update.diffUnitySemantic = unitySemantic === "true";
      }
      if (Object.keys(update).length > 0) set(update);
    } catch {
      // DB might not be ready yet — use defaults
    }
  },

  setGraphColumnVisibility: (v) => {
    set({ graphColumnVisibility: v });
    setUiState("graph_column_visibility", JSON.stringify(v)).catch(() => {});
  },

  setGraphDateFormat: (f) => {
    set({ graphDateFormat: f });
    setUiState("graph_date_format", f).catch(() => {});
  },

  setGraphDensity: (d) => {
    set({ graphDensity: d });
    setUiState("graph_density", d).catch(() => {});
  },

  setGraphDotNodes: (on) => {
    set({ graphDotNodes: on });
    setUiState("graph_dot_nodes", on ? "true" : "false").catch(() => {});
  },

  loadGraphPreferences: async () => {
    try {
      const [visRaw, fmtRaw, densityRaw, dotsRaw] = await Promise.all([
        getUiState("graph_column_visibility"),
        getUiState("graph_date_format"),
        getUiState("graph_density"),
        getUiState("graph_dot_nodes"),
      ]);
      const update: Partial<RepoState> = {};
      if (visRaw) {
        try {
          const parsed = JSON.parse(visRaw) as Record<string, unknown>;
          update.graphColumnVisibility = {
            sha: parsed.sha === true,
            author: parsed.author === true,
            date: parsed.date === true,
          };
        } catch { /* malformed — keep default */ }
      }
      if (fmtRaw === "relative" || fmtRaw === "short" || fmtRaw === "long" || fmtRaw === "iso") {
        update.graphDateFormat = fmtRaw;
      }
      if (densityRaw === "comfortable" || densityRaw === "compact") {
        update.graphDensity = densityRaw;
      }
      if (dotsRaw === "true" || dotsRaw === "false") {
        update.graphDotNodes = dotsRaw === "true";
      }
      if (Object.keys(update).length > 0) set(update);
    } catch {
      // DB might not be ready yet — use defaults
    }
  },

  setSidebarSection: (section, open) => {
    const next = { ...get().sidebarSections, [section]: open };
    set({ sidebarSections: next });
    setUiState("sidebar_sections", JSON.stringify(next)).catch(() => {});
  },

  loadSidebarPreferences: async () => {
    try {
      const [raw, hiddenRaw] = await Promise.all([
        getUiState("sidebar_sections"),
        getUiState("ci_hidden_sources"),
      ]);
      if (raw) {
        try {
          const parsed = JSON.parse(raw) as Record<string, unknown>;
          set({
            sidebarSections: {
              branches: parsed.branches !== false,
              ci: parsed.ci === true,
              stashes: parsed.stashes !== false,
              tags: parsed.tags !== false,
              worktrees: parsed.worktrees !== false,
            },
          });
        } catch { /* malformed — keep defaults */ }
      }
      if (hiddenRaw) {
        try {
          const arr = JSON.parse(hiddenRaw) as string[];
          set({ ciHiddenSources: new Set(arr) });
        } catch { /* malformed — keep defaults */ }
      }
    } catch {
      // DB might not be ready yet — use defaults
    }
  },

  // ── CI actions ─────────────────────────────────────────────────────────────

  loadCiPipelines: async () => {
    const forgeStatus = get().forgeStatus;
    if (!forgeStatus?.has_token) {
      // No forge token — clear any pipelines carried over from a previous repo.
      set({ ciPipelines: [], ciJobsMap: {}, ciSelectedPipelineId: null, ciLoading: false });
      return;
    }

    set({ ciLoading: true });
    try {
      const pipelines = await getPipelinesForBranch(null, 10);
      set({ ciPipelines: pipelines, ciLoading: false });

      // Fetch jobs — only re-fetch for active/new pipelines, reuse cached for settled ones.
      // A pipeline can report settled while its jobs were last cached mid-flight (the poll that
      // observes the settle is the one that must capture the jobs' final states), so also
      // re-fetch when any cached job is still non-terminal.
      const isUnsettled = (s: PipelineStatus) => s === "queued" || s === "in_progress";
      const prevJobsMap = get().ciJobsMap;
      const toFetch = pipelines.filter(
        (p) =>
          isUnsettled(p.status) ||
          !(p.id in prevJobsMap) ||
          (prevJobsMap[p.id] ?? []).some((j) => isUnsettled(j.status)),
      );
      const entries = await Promise.all(
        toFetch.map(async (p) => {
          try {
            const jobs = await getPipelineJobs(p.id);
            return [p.id, jobs] as const;
          } catch {
            return [p.id, [] as CiJob[]] as const;
          }
        }),
      );
      const jobsMap: Record<number, CiJob[]> = {};
      for (const p of pipelines) {
        const fetched = entries.find(([id]) => id === p.id);
        jobsMap[p.id] = fetched ? fetched[1] : (prevJobsMap[p.id] ?? []);
      }
      // GitLab child pipelines (trigger jobs), nested at most 2 levels deep. Same cache rule:
      // reuse cached jobs only when they and the bridge job pointing at them are all settled.
      for (let level = 0; level < 2; level++) {
        const children = Object.values(jobsMap)
          .flat()
          .flatMap((j) =>
            j.child_pipeline_id != null && !(j.child_pipeline_id in jobsMap)
              ? [[j.child_pipeline_id, j.status] as const]
              : [],
          );
        if (children.length === 0) break;
        const childEntries = await Promise.all(
          children.map(async ([id, bridgeStatus]) => {
            const cached = prevJobsMap[id];
            if (cached && !isUnsettled(bridgeStatus) && !cached.some((j) => isUnsettled(j.status))) {
              return [id, cached] as const;
            }
            try {
              return [id, await getPipelineJobs(id)] as const;
            } catch {
              return [id, [] as CiJob[]] as const;
            }
          }),
        );
        for (const [id, jobs] of childEntries) jobsMap[id] = jobs;
      }
      set({ ciJobsMap: jobsMap });

      // Auto-expand the latest pipeline
      if (pipelines.length > 0 && get().ciSelectedPipelineId == null) {
        set({ ciSelectedPipelineId: pipelines[0].id });
      }

      // Auto-start polling if any pipeline is still active — consider job-level status too,
      // so we keep polling until the jobs settle, not just the pipeline.
      const hasActive = pipelines.some(
        (p) => isUnsettled(p.status) || flattenJobs(p.id, jobsMap).some((j) => isUnsettled(j.status)),
      );
      if (hasActive) get().startCiPolling();
    } catch {
      set({ ciPipelines: [], ciLoading: false });
    }
  },

  toggleCiPipeline: (pipelineId: number) => {
    const current = get().ciSelectedPipelineId;
    set({ ciSelectedPipelineId: current === pipelineId ? null : pipelineId });
  },

  toggleCiSourceFilter: (source: string) => {
    const hidden = new Set(get().ciHiddenSources);
    if (hidden.has(source)) hidden.delete(source);
    else hidden.add(source);
    set({ ciHiddenSources: hidden });
    setUiState("ci_hidden_sources", JSON.stringify([...hidden])).catch(() => {});
  },

  loadCiJobLog: async (jobId: number) => {
    // Clear any active diff so the CI log viewer can show in the center pane
    set({ ciSelectedJobId: jobId, ciJobLog: null, activeDiff: null, largeDiffPending: null, selectedFilePath: null });
    try {
      const log = await getCiJobLog(jobId);
      set({ ciJobLog: log });
    } catch (e) {
      set({ ciJobLog: `Failed to load log: ${e}` });
    }
  },

  clearCiJobLog: () => {
    set({ ciSelectedJobId: null, ciJobLog: null });
  },

  startCiPolling: () => {
    if (get().ciPolling) return;
    set({ ciPolling: true });

    const poll = async () => {
      while (get().ciPolling) {
        await get().loadCiPipelines();

        // Stop polling once all pipelines AND their jobs are settled
        const isUnsettled = (s: PipelineStatus) => s === "queued" || s === "in_progress";
        const jobsMap = get().ciJobsMap;
        const active = get().ciPipelines.some(
          (p) => isUnsettled(p.status) || flattenJobs(p.id, jobsMap).some((j) => isUnsettled(j.status)),
        );
        if (!active) {
          set({ ciPolling: false });
          return;
        }

        await new Promise((r) => setTimeout(r, 15_000));
      }
    };
    poll();
  },

  stopCiPolling: () => {
    set({ ciPolling: false });
  },

  // ── LFS actions ────────────────────────────────────────────────────────────

  loadLfsInfo: async (full = false) => {
    try {
      // Default: lightweight file-read check (<1ms) — just sets initialized flag
      // for the sidebar badge. Full details (tracked patterns, file counts) are
      // loaded on-demand when the user opens the LFS panel, because spawning
      // git lfs Go binaries takes 2-5s on Windows and freezes the app.
      const info = full ? await lfsGetInfo() : await lfsCheckInitialized();
      set({ lfsInfo: info });
    } catch {
      // LFS info is non-critical — silently ignore
    }
  },

  loadClaudeAvailable: async () => {
    const [available, model, body] = await Promise.all([
      aiAvailable().catch(() => false),
      getUiState("ai_model").catch(() => null),
      getUiState("suggest_body").catch(() => null),
    ]);
    set({ claudeAvailable: available, suggestBody: body === "1", ...(model ? { aiModel: model } : {}) });
  },

  setAiModel: (model) => {
    set({ aiModel: model });
    setUiState("ai_model", model).catch(() => {});
  },

  setSuggestBody: (on) => {
    set({ suggestBody: on });
    setUiState("suggest_body", on ? "1" : "0").catch(() => {});
  },

  initializeLfs: async () => {
    set({ isLoading: true });
    try {
      await lfsInitialize();
      showSuccess("Initialize LFS", "LFS initialised in this repository");
      await get().loadLfsInfo(true);
    } catch (e) {
      showError("Initialize LFS", e);
    } finally {
      set({ isLoading: false });
    }
  },

  trackLfsPattern: async (pattern: string) => {
    set({ isLoading: true });
    try {
      await lfsTrackCmd(pattern);
      showSuccess("Track LFS Pattern", `Tracking "${pattern}" with LFS`);
      await get().loadLfsInfo(true);
    } catch (e) {
      showError("Track LFS Pattern", e);
    } finally {
      set({ isLoading: false });
    }
  },

  untrackLfsPattern: async (pattern: string) => {
    set({ isLoading: true });
    try {
      await lfsUntrackCmd(pattern);
      showSuccess("Untrack LFS Pattern", `Untracked "${pattern}" from LFS`);
      await get().loadLfsInfo(true);
    } catch (e) {
      showError("Untrack LFS Pattern", e);
    } finally {
      set({ isLoading: false });
    }
  },

  pruneLfsObjects: async () => {
    set({ isLoading: true });
    try {
      await lfsPruneCmd();
      showSuccess("Prune LFS Objects", "LFS objects pruned");
      await get().loadLfsInfo(true);
    } catch (e) {
      showError("Prune LFS Objects", e);
    } finally {
      set({ isLoading: false });
    }
  },
}));
